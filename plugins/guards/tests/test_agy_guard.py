"""Tests for plugins/guards/scripts/agy_guard.py."""

from __future__ import annotations

import datetime
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import cast

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "agy_guard.py"
GOOD_PROMPT = (
    "Audit the parser in src/parser.py for unbounded reads. "
    "Return file:line findings under 300 words."
)
SUB_IDS = [
    "11111111-1111-4111-8111-111111111111",
    "22222222-2222-4222-8222-222222222222",
    "33333333-3333-4333-8333-333333333333",
    "44444444-4444-4444-8444-444444444444",
    "55555555-5555-4555-8555-555555555555",
]
PARENT_ID = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"


def _iso(offset_s: int = 0) -> str:
    ts = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=offset_s)
    return ts.isoformat().replace("+00:00", "Z")


class AgyGuardTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.brain = self.root / "brain"
        self.parent_dir = self.brain / PARENT_ID
        self.transcript = self.parent_dir / ".system_generated" / "logs" / "transcript.jsonl"
        self.transcript.parent.mkdir(parents=True)
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def write_events(self, path: Path, events: list[dict[str, object]]) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")

    def add_subagent(self, sub_id: str, events: list[dict[str, object]]) -> None:
        sub_dir = self.parent_dir / ".system_generated" / "subagents"
        sub_dir.mkdir(parents=True, exist_ok=True)
        (sub_dir / f"{sub_id}.json").write_text(
            json.dumps({"conversationId": sub_id, "state": "SUBAGENT_STATE_ALIVE"}),
            encoding="utf-8",
        )
        tpath = self.brain / sub_id / ".system_generated" / "logs" / "transcript.jsonl"
        self.write_events(tpath, events)

    def run_guard(
        self,
        mode: str,
        payload: object,
        env_extra: dict[str, str] | None = None,
    ) -> tuple[int, dict[str, object], str]:
        raw = payload if isinstance(payload, str) else json.dumps(payload)
        env = dict(os.environ)
        env.pop("GUARD_TURN_CAP", None)
        if env_extra:
            env.update(env_extra)
        done = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), mode],
            input=raw,
            capture_output=True,
            text=True,
            env=env,
            timeout=10,
            check=False,
        )
        parsed = cast("dict[str, object]", json.loads(done.stdout.strip()))
        return done.returncode, parsed, done.stderr

    def agent_payload(
        self, prompt: str = GOOD_PROMPT, model: str = "inherit", model_name: str = "auto"
    ) -> dict[str, object]:
        return {
            "conversationId": PARENT_ID,
            "transcriptPath": str(self.transcript),
            "artifactDirectoryPath": str(self.artifacts),
            "modelName": model_name,
            "toolCall": {
                "name": "invoke_subagent",
                "args": {"TypeName": "research", "Prompt": prompt, "Model": model},
            },
        }

    def test_brief_check_and_bypass_and_escalation(self) -> None:
        self.write_events(
            self.transcript,
            [{"type": "PLANNER_RESPONSE", "created_at": _iso(), "model": "gemini-4-neon-medium"}],
        )
        for attempt in range(3):
            code, out, _ = self.run_guard("agent", self.agent_payload(prompt="short"))
            self.assertEqual(code, 0)
            self.assertEqual(out.get("decision"), "deny")
            if attempt == 2:
                self.assertIn("GUARD_BYPASS_BRIEF=1", str(out.get("reason")))
        code, out, _ = self.run_guard(
            "agent", self.agent_payload(prompt="short GUARD_BYPASS_BRIEF=1")
        )
        self.assertEqual((code, out), (0, {}))
        # State files live under artifactDirectoryPath/scratch/, never inside .system_generated/logs
        self.assertTrue((self.artifacts / "scratch" / "agy-guard-launches.jsonl").is_file())
        self.assertEqual(list(self.transcript.parent.iterdir()), [self.transcript])

    def test_sequential_launches_release_holds_on_subagent_replies(self) -> None:
        self.write_events(
            self.transcript,
            [
                {
                    "type": "PLANNER_RESPONSE",
                    "created_at": _iso(-10),
                    "model": "gemini-4-neon-medium",
                }
            ],
        )
        for _ in range(4):
            code, out, _ = self.run_guard("agent", self.agent_payload())
            self.assertEqual((code, out), (0, {}))
        # 5th launch blocked while all 4 holds are still unanswered
        code, out, _ = self.run_guard("agent", self.agent_payload())
        self.assertEqual(code, 0)
        self.assertEqual(out.get("decision"), "deny")
        self.assertIn("4 subagent launches active", str(out.get("reason")))
        # Once 1 subagent emits a PLANNER_RESPONSE after the hold, the 5th launch passes
        self.add_subagent(
            SUB_IDS[0],
            [{"type": "PLANNER_RESPONSE", "created_at": _iso(5), "model": "gemini-4-neon-medium"}],
        )
        code, out, _ = self.run_guard("agent", self.agent_payload())
        self.assertEqual((code, out), (0, {}))

    def test_inherit_uses_transcript_model_before_auto_and_enforces_claude_ceiling_and_budget(
        self,
    ) -> None:
        # Parent ran claude-fable-5-1 while modelName is "auto" -> ceiling MUST deny
        self.write_events(
            self.transcript,
            [
                {
                    "type": "PLANNER_RESPONSE",
                    "created_at": _iso(-5),
                    "model": "claude-fable-5-1-high",
                }
            ],
        )
        code, out, _ = self.run_guard(
            "agent", self.agent_payload(model="inherit", model_name="auto")
        )
        self.assertEqual(code, 0)
        self.assertEqual(out.get("decision"), "deny")
        self.assertIn("above the ceiling", str(out.get("reason")))

        # Unknown claude-* model fails closed too (non-Claude gemini-* skips USD pricing)
        code, out, _ = self.run_guard("agent", self.agent_payload(model="claude-fable-5-2"))
        self.assertEqual(code, 0)
        self.assertEqual(out.get("decision"), "deny")
        self.assertIn("unknown model claude-fable-5-2", str(out.get("reason")))

        # Parent runs claude-opus-5-5-medium with $10 default budget; subagent spent $9.90
        self.write_events(
            self.transcript,
            [
                {
                    "type": "PLANNER_RESPONSE",
                    "created_at": _iso(-5),
                    "model": "claude-opus-5-5-medium",
                }
            ],
        )
        self.add_subagent(
            SUB_IDS[1],
            [
                {
                    "type": "PLANNER_RESPONSE",
                    "created_at": _iso(-2),
                    "model": "claude-opus-5-5-medium",
                    "input_tokens": 0,
                    "cache_read_tokens": 0,
                    "output_tokens": 495_000,  # 0.495M * $20 = $9.90
                }
            ],
        )
        code, out, _ = self.run_guard(
            "agent", self.agent_payload(model="inherit", model_name="auto")
        )
        self.assertEqual(code, 0)
        self.assertEqual(out.get("decision"), "deny")
        self.assertIn("exceeds budget $10.00", str(out.get("reason")))

        # Plain-yes approval paired with prior "proposed budget $15" raises budget and allows
        self.write_events(
            self.transcript,
            [
                {
                    "type": "PLANNER_RESPONSE",
                    "created_at": _iso(-4),
                    "model": "claude-opus-5-5-medium",
                    "content": "Let's fan out.\nproposed budget $15",
                },
                {
                    "type": "USER_INPUT",
                    "created_at": _iso(-3),
                    "content": "<USER_REQUEST>\nyes, go ahead\n</USER_REQUEST>\n<meta>ctx</meta>",
                },
            ],
        )
        code, out, _ = self.run_guard(
            "agent", self.agent_payload(model="inherit", model_name="auto")
        )
        self.assertEqual((code, out), (0, {}))

    def test_turn_cap_and_overrides_and_reset_on_user_input(self) -> None:
        self.write_events(
            self.transcript,
            [
                {"type": "USER_INPUT", "created_at": _iso(-10), "content": "start"},
                {
                    "type": "PLANNER_RESPONSE",
                    "created_at": _iso(-5),
                    "input_tokens": 5_000_000,
                    "output_tokens": 100_000,
                    "cache_read_tokens": 5_500_000,
                },
            ],
        )
        payload: dict[str, object] = {
            "conversationId": PARENT_ID,
            "transcriptPath": str(self.transcript),
            "artifactDirectoryPath": str(self.artifacts),
            "toolCall": {"name": "read_file", "args": {}},
        }
        code, out, _ = self.run_guard("turn", payload)
        self.assertEqual(code, 0)
        self.assertEqual(out.get("decision"), "deny")
        self.assertIn("exceed cap 10M", str(out.get("reason")))

        # GUARD_TURN_CAP=20m raises the default
        code, out, _ = self.run_guard("turn", payload, env_extra={"GUARD_TURN_CAP": "20m"})
        self.assertEqual((code, out), (0, {}))

        # User typing "turn cap 15m" resets the turn and raises cap
        self.write_events(
            self.transcript,
            [
                {
                    "type": "USER_INPUT",
                    "created_at": _iso(-10),
                    "content": "<USER_REQUEST>\nturn cap 15m\n</USER_REQUEST>\n<meta>ctx</meta>",
                },
                {
                    "type": "PLANNER_RESPONSE",
                    "created_at": _iso(-5),
                    "input_tokens": 11_000_000,
                    "output_tokens": 0,
                    "cache_read_tokens": 0,
                },
            ],
        )
        code, out, _ = self.run_guard("turn", payload)
        self.assertEqual((code, out), (0, {}))

    def test_malformed_stdin_fails_closed_in_agent_mode(self) -> None:
        code, out, _ = self.run_guard("agent", "{not json")
        self.assertEqual(code, 0)
        self.assertEqual(out.get("decision"), "deny")
        self.assertIn("not JSON", str(out.get("reason")))


if __name__ == "__main__":
    unittest.main()
