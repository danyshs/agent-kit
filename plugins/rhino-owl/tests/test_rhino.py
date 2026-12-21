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


if __name__ == "__main__":
    unittest.main()
