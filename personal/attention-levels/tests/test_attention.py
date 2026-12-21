"""Tests for attention.py. Run: python3 -I claude/hooks/test_attention.py

Each case pipes hook JSON into the script as a subprocess with HOME in a temp dir, then reads
stdout and the level file. ATTENTION_PATH points the suite at a mutant copy.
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
ATTENTION = Path(os.environ.get("ATTENTION_PATH", str(HERE.parent / "scripts" / "attention.py")))
SESSION = "session-1"
LOW, MEDIUM, HIGH = "(ENABLE_LOW_ENERGY)", "(ENABLE_MEDIUM_ENERGY)", "(ENABLE_HIGH_ENERGY)"
LINES_MAX = 100


class AttentionTest(unittest.TestCase):
    def setUp(self) -> None:
        self.home = tempfile.TemporaryDirectory()
        self.level_file = Path(self.home.name) / ".claude" / "attention" / SESSION

    def tearDown(self) -> None:
        self.home.cleanup()

    def run_hook(self, prompt: str, session: str = SESSION) -> tuple[str, str]:
        hook_input = json.dumps({"session_id": session, "prompt": prompt})
        env = dict(os.environ, HOME=self.home.name)
        done = subprocess.run(
            [sys.executable, "-I", str(ATTENTION)],
            input=hook_input,
            capture_output=True,
            text=True,
            env=env,
            timeout=10,
            check=False,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout.strip(), done.stderr.strip()

    def levels(self) -> list[str]:
        text = self.level_file.read_text(encoding="utf-8")
        return [line.split()[1] for line in text.split("\n") if line.strip()]

    # -- the trigger rule

    def test_trigger_at_end_of_sentence_counts(self) -> None:
        out, _ = self.run_hook(f"whatever you suggest, I'm at {LOW}")
        self.assertTrue(out.startswith("Attention level: Low (set by the user"), out)
        self.assertEqual(self.levels(), ["LOW"])

    def test_inline_code_does_not_count(self) -> None:
        out, _ = self.run_hook(f"the doc says `{LOW}` sets it")
        self.assertIn("Medium (default", out)

    def test_fenced_block_does_not_count(self) -> None:
        out, _ = self.run_hook(f"look:\n```\n{LOW}\n```\nok")
        self.assertIn("Medium (default", out)

    def test_tilde_fence_does_not_count(self) -> None:
        out, _ = self.run_hook(f"~~~\n{HIGH}\n~~~")
        self.assertIn("Medium (default", out)

    def test_unclosed_fence_runs_to_end(self) -> None:
        out, _ = self.run_hook(f"```\nsome code\n{LOW}")
        self.assertIn("Medium (default", out)

    def test_unpaired_backtick_leaves_trigger(self) -> None:
        out, _ = self.run_hook(f"a stray ` then {HIGH}")
        self.assertIn("High (set by the user", out)

    def test_last_trigger_wins(self) -> None:
        out, _ = self.run_hook(f"{LOW} no wait {HIGH}")
        self.assertIn("High (set by the user", out)

    def test_lookalikes_do_nothing(self) -> None:
        for prompt in ("(LOW)", "[LOW]", "low energy", "(enable_low_energy)", "ENABLE_LOW_ENERGY"):
            out, _ = self.run_hook(prompt)
            self.assertIn("Medium (default", out, prompt)
        self.assertEqual(self.levels(), ["MEDIUM"])

    # -- the level over a session

    def test_level_persists_across_prompts(self) -> None:
        self.run_hook(LOW)
        out, _ = self.run_hook("carry on")
        self.assertIn("Low (set by the user", out)
        self.assertEqual(self.levels(), ["LOW"])

    def test_medium_after_low(self) -> None:
        self.run_hook(LOW)
        out, _ = self.run_hook(MEDIUM)
        self.assertIn("Medium (set by the user", out)
        self.assertEqual(self.levels(), ["LOW", "MEDIUM"])

    def test_other_session_is_separate(self) -> None:
        self.run_hook(LOW)
        out, _ = self.run_hook("hello", session="session-2")
        self.assertIn("Medium (default", out)

    # -- failures fall back to Medium, loudly

    def test_bad_session_id(self) -> None:
        out, err = self.run_hook(LOW, session="../escape")
        self.assertEqual(out, "Attention level: Medium (hook error)")
        self.assertIn("bad session_id", err)

    def test_bad_level_file_falls_back(self) -> None:
        self.level_file.parent.mkdir(parents=True)
        self.level_file.write_text("2026-11-16T00:00:00Z BOGUS user\n", encoding="utf-8")
        out, err = self.run_hook("hi")
        self.assertEqual(out, "Attention level: Medium (hook error)")
        self.assertIn("bad level file line", err)

    def test_error_mark_then_next_prompt_restores_level(self) -> None:
        self.run_hook(LOW)
        with self.level_file.open("a", encoding="utf-8") as handle:
            handle.write("2026-11-16T00:00:00Z ? error\n")
        out, _ = self.run_hook("next")
        self.assertIn("Low (set by the user", out)
        self.assertEqual(self.levels(), ["LOW", "?", "LOW"])

    def test_line_cap(self) -> None:
        self.level_file.parent.mkdir(parents=True)
        lines = "".join(
            f"2026-11-16T00:00:00Z {'LOW' if i % 2 else 'HIGH'} user\n" for i in range(LINES_MAX)
        )
        self.level_file.write_text(lines, encoding="utf-8")
        out, err = self.run_hook(MEDIUM)
        self.assertEqual(out, "Attention level: Medium (hook error)")
        self.assertIn("cap", err)
        self.assertEqual(len(self.levels()), LINES_MAX)

    def test_non_object_input(self) -> None:
        env = dict(os.environ, HOME=self.home.name)
        done = subprocess.run(
            [sys.executable, "-I", str(ATTENTION)],
            input="[1]",
            capture_output=True,
            text=True,
            env=env,
            timeout=10,
            check=False,
        )
        self.assertEqual(done.stdout.strip(), "Attention level: Medium (hook error)")

    # -- Antigravity (--harness agy) proto3 / PreInvocation contract

    def run_agy(self, payload: object) -> tuple[dict[str, object], str]:
        raw = payload if isinstance(payload, str) else json.dumps(payload)
        env = dict(os.environ, HOME=self.home.name)
        done = subprocess.run(
            [sys.executable, "-I", str(ATTENTION), "--harness", "agy"],
            input=raw,
            capture_output=True,
            text=True,
            env=env,
            timeout=10,
            check=False,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        return json.loads(done.stdout.strip()), done.stderr.strip()

    def test_agy_pre_invocation_proto3_defaults_and_non_zero_skip(self) -> None:
        # proto3 omits invocationNum=0 and empty lastUserInput
        out, _ = self.run_agy({"conversationId": SESSION})
        steps = out.get("injectSteps")
        assert isinstance(steps, list) and len(steps) == 1
        msg = steps[0]["systemMessage"]["systemMessage"]
        self.assertIn("Attention level: Medium (default", msg)

        # trigger in lastUserInput sets Low on invocationNum=0
        out, _ = self.run_agy({"conversationId": SESSION, "invocationNum": 0, "lastUserInput": LOW})
        msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
        self.assertIn("Attention level: Low (set by the user", msg)

        # invocationNum > 0 emits empty JSON {}
        out, _ = self.run_agy(
            {"conversationId": SESSION, "invocationNum": 2, "lastUserInput": HIGH}
        )
        self.assertEqual(out, {})
        self.assertEqual(self.levels(), ["MEDIUM", "LOW"])

    def test_agy_malformed_stdin_and_error_marking(self) -> None:
        out, _ = self.run_agy("{not json")
        msg = out["injectSteps"][0]["systemMessage"]["systemMessage"]
        self.assertEqual(msg, "Attention level: Medium (hook error)")

        # corrupt level file marks `? error` using conversationId
        self.level_file.parent.mkdir(parents=True)
        self.level_file.write_text("2026-11-16T00:00:00Z BOGUS user\n", encoding="utf-8")
        out, _ = self.run_agy({"conversationId": SESSION, "lastUserInput": "hi"})
        self.assertEqual(
            out["injectSteps"][0]["systemMessage"]["systemMessage"],
            "Attention level: Medium (hook error)",
        )
        self.assertEqual(self.levels()[-1], "?")


if __name__ == "__main__":
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(AttentionTest)
    print(f"cases: {suite.countTestCases()}")
    result = unittest.TextTestRunner(verbosity=1).run(suite)
    sys.exit(0 if result.wasSuccessful() else 1)
