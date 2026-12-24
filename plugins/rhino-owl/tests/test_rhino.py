"""Tests for rhino.py. Run: python3 -I plugins/rhino-owl/tests/test_rhino.py

Goal: verify every swarm safety invariant in rhino.py — neutral worker prompts with
no-substitution, split Owl vs Rhino deny lists, per-rhino base_sha capture and mismatch
flagging, per-rhino partial cleanup plus atomic complete results gating owl(), Owl
explicit_push_urls refusal, post-run UTC expires_at stamping and retry replacement.
Method: load rhino.py in-process and fake external git/claude subprocess boundaries in a
throwaway temp directory so no real repo or API call is touched.
"""

from __future__ import annotations

import datetime
import importlib.machinery
import importlib.util
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import ModuleType
from typing import cast

HERE = Path(__file__).resolve().parent
SCRIPTS = HERE.parent / "scripts"
RHINO = Path(os.environ.get("RHINO_SCRIPT_PATH", str(SCRIPTS / "rhino.py")))


def load_rhino() -> ModuleType:
    loader = importlib.machinery.SourceFileLoader("rhino_under_test", str(RHINO))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None, RHINO
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    loader.exec_module(module)
    return module


class RhinoSwarmTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name) / "repo"
        self.root.mkdir()
        (self.root / "rom").mkdir()
        self.rhino = load_rhino()
        self.sheet_path = self.root / "rom" / "topic.json"
        self.sheet_path.write_text(
            json.dumps(
                {
                    "owl_model": "sonnet",
                    "owl_cap_usd": 1.0,
                    "rhinos": [
                        {
                            "name": "alpha",
                            "question": "Does X work?",
                            "direction": "Try path A",
                            "axis": "transport",
                            "label": "frontier",
                            "stop_point": "prints OK",
                            "model": "sonnet",
                            "cap_usd": 1.0,
                        },
                        {
                            "name": "beta",
                            "question": "Does X work?",
                            "direction": "Try path B",
                            "axis": "transport",
                            "label": "control",
                            "stop_point": "prints OK",
                            "model": "sonnet",
                            "cap_usd": 1.0,
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        self.sheet = self.rhino.load_sheet(self.sheet_path)

    def tearDown(self) -> None:
        self.temp.cleanup()

    def test_rhino_prompt_is_neutral_and_requires_no_substitution_and_commands(self) -> None:
        control = self.sheet.rhinos[1]
        prompt = cast(str, self.rhino.rhino_prompt(control, user_present=False))
        self.assertNotIn("expected to be weaker", prompt)
        self.assertNotIn("Label:", prompt)
        self.assertIn("do not substitute a different approach", prompt)
        self.assertIn("literal output and exit code", prompt)

    def test_owl_denied_tools_blocks_git_mutations_without_blocking_rhinos(self) -> None:
        rhino_cmd = cast(list[str], self.rhino.claude_command("sonnet", 1.0, "rom-a", "hi"))
        owl_cmd = cast(
            list[str],
            self.rhino.claude_command(
                "sonnet", 1.0, None, "hi", denied_tools=self.rhino.OWL_DENIED_TOOLS
            ),
        )
        rhino_denied = rhino_cmd[rhino_cmd.index("--disallowedTools") + 1]
        owl_denied = owl_cmd[owl_cmd.index("--disallowedTools") + 1]
        self.assertNotIn("git commit", rhino_denied)
        for blocked in ("git commit", "git checkout", "git reset", "git switch", "git restore"):
            self.assertIn(blocked, owl_denied)

    def test_validate_results_complete_refuses_partial_or_mismatched_results(self) -> None:
        with self.assertRaises(self.rhino.Refused):
            self.rhino.validate_results_complete(self.sheet, {"complete": False, "rhinos": []})
        with self.assertRaises(self.rhino.Refused):
            self.rhino.validate_results_complete(
                self.sheet, {"complete": True, "rhinos": [{"name": "alpha"}]}
            )
        with self.assertRaises(self.rhino.Refused):
            self.rhino.validate_results_complete(
                self.sheet,
                {"complete": True, "rhinos": [{"name": "alpha"}, {"name": "wrong"}]},
            )
        self.rhino.validate_results_complete(
            self.sheet,
            {"complete": True, "rhinos": [{"name": "alpha"}, {"name": "beta"}]},
        )

    def test_stamp_proposed_ledger_adds_and_replaces_header_preserving_rows(self) -> None:
        ledger = self.root / "rom" / "proposed-ledger.md"
        t1 = datetime.datetime(2026, 12, 20, 12, 0, 0, tzinfo=datetime.timezone.utc)
        self.assertFalse(self.rhino.stamp_proposed_ledger(ledger, "topic", "done", now=t1))
        ledger.write_text("| F? | observed ok | log |\n", encoding="utf-8")
        self.assertTrue(self.rhino.stamp_proposed_ledger(ledger, "topic", "capped", now=t1))
        first = ledger.read_text(encoding="utf-8")
        self.assertIn(
            "<!-- rhino-owl batch: topic | status: capped | expires_at: 2026-12-21T12:00:00Z -->",
            first,
        )
        self.assertIn("| F? | observed ok | log |", first)
        # retry updates the batch header in place without duplicating it or dropping prior rows
        t2 = datetime.datetime(2026, 12, 20, 14, 30, 0, tzinfo=datetime.timezone.utc)
        self.assertTrue(self.rhino.stamp_proposed_ledger(ledger, "topic", "done", now=t2))
        second = ledger.read_text(encoding="utf-8")
        self.assertEqual(second.count("<!-- rhino-owl batch: topic"), 1)
        self.assertIn(
            "<!-- rhino-owl batch: topic | status: done | expires_at: 2026-12-21T14:30:00Z -->",
            second,
        )
        self.assertIn("| F? | observed ok | log |", second)

    def test_launch_records_per_rhino_base_sha_cleans_partials_and_owl_fences(self) -> None:
        shas = iter(["1111111111111111", "2222222222222222"])
        seen_partials: list[bool] = []
        owl_commands: list[list[str]] = []
        main_log = self.root / "main.jsonl"
        main_log.write_text("", encoding="utf-8")

        def fake_run_session(command: list[str], _cwd: Path) -> dict[str, object]:
            if "-w" in command:
                wt_name = command[command.index("-w") + 1]
                wt = self.root / ".claude" / "worktrees" / wt_name
                wt.mkdir(parents=True, exist_ok=True)
                (wt / "rhino.log").write_text("ran cmd\nSTATUS: done\n", encoding="utf-8")
                return {
                    "exit": 0,
                    "subtype": "success",
                    "cost_usd": 0.25,
                    "session": f"s-{wt_name}",
                }
            owl_commands.append(command)
            (self.root / "rom" / "proposed-ledger.md").write_text("| F? | ok | ev |\n")
            return {"exit": 0, "subtype": "success", "cost_usd": 0.20, "session": "s-owl"}

        def fake_write_partial(path: Path, payload: dict[str, object]) -> None:
            orig_write_json(path, payload)
            if path.name.endswith(".partial.json"):
                seen_partials.append(path.is_file())

        def fake_repo_root(_start: Path) -> Path:
            return self.root

        def fake_no_push_urls(_root: Path) -> str:
            return ""

        def fake_has_push_urls(_root: Path) -> str:
            return "remote.origin.pushurl x"

        def fake_dirty(_root: Path) -> list[str]:
            return []

        def fake_main_transcript(_session: str) -> Path:
            return main_log

        def fake_check_budget(_main: Path, _models: list[str], _usd: float) -> str:
            return "ok"

        def fake_git_head(_root: Path) -> str:
            return next(shas)

        def fake_copy_transcript(_main: Path, session: object) -> str:
            return f"/copied/{session}"

        orig_write_json = self.rhino.write_json_atomic
        setattr(self.rhino, "repo_root", fake_repo_root)  # noqa: B010
        setattr(self.rhino, "explicit_push_urls", fake_no_push_urls)  # noqa: B010
        setattr(self.rhino, "dirty_tracked_files", fake_dirty)  # noqa: B010
        setattr(self.rhino, "main_transcript", fake_main_transcript)  # noqa: B010
        setattr(self.rhino, "check_budget", fake_check_budget)  # noqa: B010
        setattr(self.rhino, "git_head", fake_git_head)  # noqa: B010
        setattr(self.rhino, "run_session", fake_run_session)  # noqa: B010
        setattr(self.rhino, "copy_transcript", fake_copy_transcript)  # noqa: B010
        setattr(self.rhino, "write_json_atomic", fake_write_partial)  # noqa: B010

        status = cast(int, self.rhino.launch(self.sheet, "sess-1", user_present=False))
        self.assertEqual(status, 0)
        self.assertEqual(seen_partials, [True, True])
        # partial files removed after atomic final results.json lands
        self.assertFalse(self.rhino.partial_path(self.sheet, "alpha").exists())
        self.assertFalse(self.rhino.partial_path(self.sheet, "beta").exists())
        results_path = self.sheet_path.with_suffix(".results.json")
        recorded = json.loads(results_path.read_text(encoding="utf-8"))
        self.assertTrue(recorded["complete"])
        self.assertTrue(recorded["base_sha_mismatch"])
        self.assertEqual(
            {row["base_sha"] for row in recorded["rhinos"]},
            {"1111111111111111", "2222222222222222"},
        )

        # owl refuses when explicit_push_urls is set
        setattr(self.rhino, "explicit_push_urls", fake_has_push_urls)  # noqa: B010
        with self.assertRaises(self.rhino.Refused):
            self.rhino.owl(self.sheet, "sess-1", user_present=False)

        # owl runs with OWL_DENIED_TOOLS and stamps proposed-ledger.md
        setattr(self.rhino, "explicit_push_urls", fake_no_push_urls)  # noqa: B010
        owl_status = cast(int, self.rhino.owl(self.sheet, "sess-1", user_present=False))
        self.assertEqual(owl_status, 0)
        self.assertEqual(len(owl_commands), 1)
        denied = owl_commands[0][owl_commands[0].index("--disallowedTools") + 1]
        self.assertIn("git commit", denied)
        ledger_text = (self.root / "rom" / "proposed-ledger.md").read_text(encoding="utf-8")
        self.assertIn("<!-- rhino-owl batch: topic | status: done | expires_at:", ledger_text)


class RhinoAntigravityTests(unittest.TestCase):
    """Verify Antigravity harness auto-detection, model mapping, budget checks, and agy launch."""

    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.base = Path(self.temp.name)
        self.root = self.base / "repo"
        self.root.mkdir()
        (self.root / "rom").mkdir()
        self.projects = self.base / "claude_projects"
        self.projects.mkdir()
        self.agy_brain = self.base / "agy_brain"
        self.agy_brain.mkdir()
        self.rhino = load_rhino()
        self.orig_projects = os.environ.get("ROM_PROJECTS_DIR")
        self.orig_agy_brain = os.environ.get("ROM_AGY_BRAIN_DIR")
        os.environ["ROM_PROJECTS_DIR"] = str(self.projects)
        os.environ["ROM_AGY_BRAIN_DIR"] = str(self.agy_brain)
        self.sheet_path = self.root / "rom" / "topic.json"
        self.sheet_path.write_text(
            json.dumps(
                {
                    "owl_model": "opus",
                    "owl_cap_usd": 1.5,
                    "rhinos": [
                        {
                            "name": "alpha",
                            "question": "Does X work?",
                            "direction": "Try path A",
                            "axis": "backend",
                            "label": "frontier",
                            "stop_point": "prints OK",
                            "model": "sonnet",
                            "cap_usd": 1.0,
                        },
                        {
                            "name": "beta",
                            "question": "Does X work?",
                            "direction": "Try path B",
                            "axis": "backend",
                            "label": "control",
                            "stop_point": "prints OK",
                            "model": "helium-medium",
                            "cap_usd": 1.0,
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        self.sheet = self.rhino.load_sheet(self.sheet_path)

    def tearDown(self) -> None:
        if self.orig_projects is None:
            os.environ.pop("ROM_PROJECTS_DIR", None)
        else:
            os.environ["ROM_PROJECTS_DIR"] = self.orig_projects
        if self.orig_agy_brain is None:
            os.environ.pop("ROM_AGY_BRAIN_DIR", None)
        else:
            os.environ["ROM_AGY_BRAIN_DIR"] = self.orig_agy_brain
        self.temp.cleanup()

    def _write_agy_transcript(self, session: str, lines: list[dict[str, object]]) -> Path:
        log = self.agy_brain / session / ".system_generated" / "logs" / "transcript.jsonl"
        log.parent.mkdir(parents=True, exist_ok=True)
        log.write_text("\n".join(json.dumps(row) for row in lines) + "\n", encoding="utf-8")
        return log

    def test_model_aliases_map_opus_neon_and_sonnet_helium_both_ways(self) -> None:
        self.assertEqual(self.rhino.resolve_model("opus", "agy"), "gemini-4-neon-high")
        self.assertEqual(self.rhino.resolve_model("neon", "agy"), "gemini-4-neon-high")
        self.assertEqual(self.rhino.resolve_model("neon-xhigh", "agy"), "gemini-4-neon-xhigh")
        self.assertEqual(self.rhino.resolve_model("sonnet", "agy"), "gemini-helium-high")
        self.assertEqual(self.rhino.resolve_model("helium", "agy"), "gemini-helium-high")
        self.assertEqual(self.rhino.resolve_model("helium-low", "agy"), "gemini-helium-low")
        self.assertEqual(self.rhino.resolve_model("haiku", "agy"), "gemini-4-hydrogen-medium")
        self.assertEqual(
            self.rhino.resolve_model("claude-sonnet-5-5-high", "agy"), "claude-sonnet-5-5-high"
        )
        self.assertEqual(self.rhino.resolve_model("neon", "claude"), "opus")
        self.assertEqual(self.rhino.resolve_model("helium", "claude"), "sonnet")
        self.assertEqual(self.rhino.resolve_model("hydrogen", "claude"), "haiku")

    def test_resolve_session_auto_detects_and_fails_closed_on_missing_or_ambiguous(self) -> None:
        with self.assertRaises(self.rhino.Refused):
            self.rhino.resolve_session("sess-missing", "auto")

        agy_log = self._write_agy_transcript("sess-agy", [])
        harness, path = self.rhino.resolve_session("sess-agy", "auto")
        self.assertEqual((harness, path), ("agy", agy_log))

        # Ambiguous when both Claude and Antigravity have the same session ID
        claude_log = self.projects / "proj" / "sess-agy.jsonl"
        claude_log.parent.mkdir(parents=True, exist_ok=True)
        claude_log.write_text("", encoding="utf-8")
        with self.assertRaises(self.rhino.Refused) as ctx:
            self.rhino.resolve_session("sess-agy", "auto")
        self.assertIn("matched both", str(ctx.exception))
        with self.assertRaises(self.rhino.Refused) as bogus_ctx:
            self.rhino.resolve_session("sess-agy", "bogus")
        self.assertIn("unknown harness", str(bogus_ctx.exception))
        self.assertEqual(self.rhino.resolve_session("sess-agy", "claude"), ("claude", claude_log))
        self.assertEqual(self.rhino.resolve_session("sess-agy", "agy"), ("agy", agy_log))

    def test_agy_command_enforces_sandbox_and_prefix_deny_syntax(self) -> None:
        rhino_cmd = cast(list[str], self.rhino.agy_command("sonnet", "prompt"))
        owl_cmd = cast(
            list[str],
            self.rhino.agy_command("opus", "prompt", denied_rules=self.rhino.AGY_OWL_DENIED_RULES),
        )
        self.assertEqual(rhino_cmd[rhino_cmd.index("--model") + 1], "gemini-helium-high")
        self.assertEqual(owl_cmd[owl_cmd.index("--model") + 1], "gemini-4-neon-high")
        self.assertIn("--sandbox", rhino_cmd)
        self.assertIn("--disable-slash-commands", rhino_cmd)
        self.assertIn("--no-server", rhino_cmd)

        r_cfg = json.loads(rhino_cmd[rhino_cmd.index("--settings") + 1])
        o_cfg = json.loads(owl_cmd[owl_cmd.index("--settings") + 1])
        self.assertTrue(r_cfg["enableTerminalSandbox"])
        self.assertEqual(r_cfg["toolPermission"], "proceed-in-sandbox")
        r_allow = r_cfg["permissions"]["allow"]
        self.assertIn("read_file(/tmp)", r_allow)
        self.assertFalse(any(rule.startswith("write_file(") for rule in r_allow))
        r_deny = r_cfg["permissions"]["deny"]
        o_deny = o_cfg["permissions"]["deny"]
        self.assertIn("mcp(*)", r_deny)
        self.assertIn("command(git push)", r_deny)
        # agy uses command(prefix), never Claude's ":*" suffix
        self.assertFalse(any(":*" in rule for rule in o_deny))
        self.assertNotIn("command(git commit)", r_deny)
        for blocked in (
            "command(git commit)",
            "command(git checkout)",
            "command(git reset)",
            "command(git switch)",
            "command(git restore)",
        ):
            self.assertIn(blocked, o_deny)

    def test_agy_budget_ceiling_and_refusal_bounds(self) -> None:
        log = self._write_agy_transcript(
            "sess-budget",
            [{"type": "USER_INPUT", "content": "<USER_REQUEST>\nbudget $3\n</USER_REQUEST>"}],
        )
        # Exact boundary ($3.00 of $3.00) passes; $3.01 refuses
        msg = cast(str, self.rhino.check_budget_agy(log, ["sonnet", "opus"], 3.0))
        self.assertIn("agy caps total $3.00 of $3.00 left", msg)
        with self.assertRaises(self.rhino.Refused) as ctx:
            self.rhino.check_budget_agy(log, ["sonnet", "opus"], 3.01)
        self.assertIn("caps total $3.01", str(ctx.exception))
        # Above ceiling (fable) and unknown models refuse fail-closed
        with self.assertRaises(self.rhino.Refused):
            self.rhino.check_budget_agy(log, ["claude-fable-5-1"], 1.0)
        with self.assertRaises(self.rhino.Refused):
            self.rhino.check_budget_agy(log, ["made-up-model"], 1.0)

    def test_agy_launch_and_owl_end_to_end_with_transcript_copy(self) -> None:
        self._write_agy_transcript(
            "sess-e2e",
            [{"type": "USER_INPUT", "content": "<USER_REQUEST>\nbudget $10\n</USER_REQUEST>"}],
        )
        seen_models: list[str] = []
        created_worktrees: list[str] = []

        def fake_ensure_worktree(root: Path, rhino_name: str) -> Path:
            wt = root / ".claude" / "worktrees" / f"rom-{rhino_name}"
            wt.mkdir(parents=True, exist_ok=True)
            created_worktrees.append(rhino_name)
            return wt

        def fake_run_agy(command: list[str], cwd: Path, resolved_model: str) -> dict[str, object]:
            seen_models.append(resolved_model)
            cid = f"cid-{cwd.name}-{len(seen_models)}"
            self._write_agy_transcript(
                cid,
                [
                    {
                        "type": "PLANNER_RESPONSE",
                        "model": resolved_model,
                        "input_tokens": 1000,
                        "cache_read_tokens": 0,
                        "output_tokens": 50,
                    }
                ],
            )
            if cwd != self.root:
                (cwd / "rhino.log").write_text("ran agy\nSTATUS: done\n", encoding="utf-8")
            else:
                (self.root / "rom" / "proposed-ledger.md").write_text("| F? | agy ok | ev |\n")
            return {
                "exit": 0,
                "subtype": "success",
                "cost_usd": 0.0,
                "session": cid,
                "model": resolved_model,
                "usage": {"input_tokens": 1000, "output_tokens": 50},
            }

        def fake_repo_root(_start: Path) -> Path:
            return self.root

        def fake_no_push_urls(_root: Path) -> str:
            return ""

        def fake_dirty(_root: Path) -> list[str]:
            return []

        def fake_git_head(_root: Path) -> str:
            return "abcdef0123456789"

        setattr(self.rhino, "repo_root", fake_repo_root)  # noqa: B010
        setattr(self.rhino, "explicit_push_urls", fake_no_push_urls)  # noqa: B010
        setattr(self.rhino, "dirty_tracked_files", fake_dirty)  # noqa: B010
        setattr(self.rhino, "git_head", fake_git_head)  # noqa: B010
        setattr(self.rhino, "ensure_agy_worktree", fake_ensure_worktree)  # noqa: B010
        setattr(self.rhino, "run_agy_session", fake_run_agy)  # noqa: B010

        rc = cast(int, self.rhino.launch(self.sheet, "sess-e2e", user_present=False))
        self.assertEqual(rc, 0)
        self.assertEqual(sorted(created_worktrees), ["alpha", "beta"])
        self.assertEqual(sorted(seen_models), ["gemini-helium-high", "gemini-helium-medium"])
        results_path = self.sheet_path.with_suffix(".results.json")
        recorded = json.loads(results_path.read_text(encoding="utf-8"))
        self.assertEqual(recorded["harness"], "agy")
        self.assertTrue(recorded["complete"])

        owl_rc = cast(int, self.rhino.owl(self.sheet, "sess-e2e", user_present=False))
        self.assertEqual(owl_rc, 0)
        self.assertIn("gemini-4-neon-high", seen_models)
        copied = sorted((self.agy_brain / "sess-e2e" / "rhinos").glob("rhino-*.jsonl"))
        self.assertEqual(len(copied), 3)
        ledger = (self.root / "rom" / "proposed-ledger.md").read_text(encoding="utf-8")
        self.assertIn("<!-- rhino-owl batch: topic | status: done | expires_at:", ledger)

    def test_parse_read_dirs_and_permission_denial_diagnostics(self) -> None:
        extra = self.base / "shared_data"
        extra.mkdir()
        parsed = cast(tuple[str, ...], self.rhino.parse_read_dirs({"read_dirs": [str(extra)]}))
        self.assertIn(str(extra), parsed)
        cmd = cast(list[str], self.rhino.agy_command("sonnet", "prompt", read_dirs=parsed))
        allow = json.loads(cmd[cmd.index("--settings") + 1])["permissions"]["allow"]
        self.assertIn(f"read_file({extra.resolve()})", allow)

        # Refuse broad roots (/ and $HOME) and missing/relative paths
        for bad in (["/"], [str(Path.home())], ["relative/dir"], ["/nonexistent/path/xyz"]):
            with self.assertRaises(self.rhino.Refused):
                self.rhino.parse_read_dirs({"read_dirs": bad})

        # Multi-line agy permission denial extracts the matching line, not the timestamp header
        denied_log = self._write_agy_transcript(
            "sess-denied",
            [
                {
                    "type": "GENERIC",
                    "content": (
                        "Created At: 2026-12-24T15:21:45-05:00\n"
                        "Completed At: 2026-12-24T15:21:45-05:00\n"
                        "Encountered error: permission check failed for read_file(/etc/passwd)"
                    ),
                }
            ],
        )
        err = self.rhino.extract_agy_permission_error(str(denied_log))
        self.assertIsNotNone(err)
        self.assertIn("permission check failed", str(err))
        self.assertNotIn("Created At:", str(err))

    def test_parse_args_accepts_harness_and_refuses_invalid(self) -> None:
        ok = cast(
            dict[str, str],
            self.rhino.parse_args(
                ["launch", "--sheet", "rom/a.json", "--session", "s1", "--harness", "agy"]
            ),
        )
        self.assertEqual(ok["harness"], "agy")
        with self.assertRaises(self.rhino.Refused):
            self.rhino.parse_args(
                ["launch", "--sheet", "rom/a.json", "--session", "s1", "--harness", "bogus"]
            )


if __name__ == "__main__":
    unittest.main()
