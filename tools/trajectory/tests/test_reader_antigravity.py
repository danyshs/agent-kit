"""Antigravity reader: discovery, subagent flattening, workspace derivation, schema & canary."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from traj import store
from traj.common import short_hash
from traj.limits import FILE_BYTES_MAX, LINES_PER_FILE_MAX, OTHER
from traj.reader_antigravity import (
    derive_session_workspace,
    find_antigravity_sessions,
    read_antigravity_session,
)
from traj.schema import Skip, check_session

PARENT = "11111111-1111-4111-8111-111111111111"
CHILD1 = "22222222-2222-4222-8222-222222222222"
GRAND = "33333333-3333-4333-8333-333333333333"
EVAL_ID = "44444444-4444-4444-8444-444444444444"
OTHER_ID = "55555555-5555-4555-8555-555555555555"


def _write_sess(
    brain: Path,
    cid: str,
    events: list[dict[str, object]],
    subagents: list[dict[str, object]] | None = None,
) -> Path:
    sdir = brain / cid
    tpath = sdir / ".system_generated" / "logs" / "transcript.jsonl"
    tpath.parent.mkdir(parents=True, exist_ok=True)
    tpath.write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")
    if subagents:
        sub_dir = sdir / ".system_generated" / "subagents"
        sub_dir.mkdir(parents=True, exist_ok=True)
        for idx, meta in enumerate(subagents):
            (sub_dir / f"s{idx}.json").write_text(json.dumps(meta), encoding="utf-8")
    return tpath


class AntigravityReaderTest(unittest.TestCase):
    def test_subagent_attachment_flattening_and_schema(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            brain = Path(tmp) / "brain"
            _write_sess(
                brain,
                PARENT,
                [
                    {
                        "type": "USER_INPUT",
                        "created_at": "2026-12-20T10:00:00.000Z",
                        "content": "CANARY_PROMPT_USER",
                    },
                    {
                        "type": "PLANNER_RESPONSE",
                        "created_at": "2026-12-20T10:00:01.000Z",
                        "model": "claude-opus-5-5-medium",
                        "thinking": "CANARY_THINKING",
                        "input_tokens": 200,
                        "output_tokens": 50,
                        "cache_read_tokens": 100,
                        "tool_calls": [
                            {
                                "name": "read_file",
                                "args": {"Path": '"/tmp/lsrpc.sh"'},
                            },
                            {
                                "name": "run_command",
                                "args": {"CommandLine": '"CANARY_CMD"'},
                            },
                        ],
                    },
                    {
                        "type": "GENERIC",
                        "created_at": "2026-12-20T10:00:02.000Z",
                        "status": "DONE",
                        "exit_code": 0,
                    },
                    {
                        "type": "GENERIC",
                        "created_at": "2026-12-20T10:00:02.500Z",
                        "status": "DONE",
                    },
                    {"type": "SYSTEM_MESSAGE", "created_at": "2026-12-20T10:00:03.000Z"},
                ],
                subagents=[
                    {
                        "conversationId": CHILD1,
                        "workspaceUris": ["file:///Users/d/dev/agent-kit"],
                    }
                ],
            )
            _write_sess(
                brain,
                CHILD1,
                [
                    {
                        "type": "PLANNER_RESPONSE",
                        "created_at": "2026-12-20T10:00:05.000Z",
                        "model": "gemini-4-neon-medium",
                        "input_tokens": 50,
                        "output_tokens": 10,
                        "tool_calls": [
                            {"name": "run_command", "args": {"CommandLine": '"kill -9"'}},
                            {
                                "name": "read_file",
                                "args": {"Path": '"/Users/d/dev/agent-kit/a.py"'},
                            },
                        ],
                    },
                    {
                        "type": "GENERIC",
                        "created_at": "2026-12-20T10:00:06.000Z",
                        "status": "ERROR",
                        "error": "CANARY_ERROR_TEXT",
                        "exit_code": -9,  # negative signal kill -> error, exit_code=None
                    },
                    {
                        "type": "GENERIC",
                        "created_at": "2026-12-20T10:00:06.500Z",
                        "status": "RUNNING",  # RUNNING -> unpaired, duration_ms=None
                    },
                ],
                subagents=[{"conversationId": GRAND}],
            )
            _write_sess(
                brain,
                GRAND,
                [
                    {
                        "type": "PLANNER_RESPONSE",
                        "created_at": "2026-12-20T10:00:08.000Z",
                        "tool_calls": [],
                    }
                ],
            )
            refs = find_antigravity_sessions(brain, 100)
            assert isinstance(refs, list)
            self.assertEqual(len(refs), 1)
            ref = refs[0]
            self.assertEqual(ref.session_id, PARENT)
            self.assertEqual(ref.skip_reason, "")
            self.assertEqual(len(ref.sub_paths), 2)

            data = read_antigravity_session(ref, LINES_PER_FILE_MAX, FILE_BYTES_MAX)
            assert not isinstance(data, Skip), data
            self.assertIsNone(check_session(data))
            self.assertEqual(data.session.workspace_label, "agent-kit")
            self.assertEqual(data.session.model_label, "claude-opus-5-5-medium")
            self.assertEqual(data.session.unpaired_calls, 1)
            # depth 0 parent + two flattened depth 1 subagents
            self.assertEqual([t.depth for t in data.turns], [0, 1, 1])
            # verify mixed pairing put exit_code=0 on run_command, None on read_file
            self.assertEqual(data.steps[0].tool, "read_file")
            self.assertIsNone(data.steps[0].exit_code)
            self.assertEqual(data.steps[1].tool, "run_command")
            self.assertEqual(data.steps[1].exit_code, 0)
            # negative exit_code -> status=error, exit_code=None
            self.assertEqual(data.steps[2].status, "error")
            self.assertIsNone(data.steps[2].exit_code)
            # RUNNING -> status=unpaired, duration_ms=None
            self.assertEqual(data.steps[3].status, "unpaired")
            self.assertIsNone(data.steps[3].duration_ms)

            # canary: zero free text survives into written events file
            out_dir = Path(tmp) / "events"
            store.write_session(out_dir, data)
            written = (out_dir / "antigravity" / f"{PARENT}.jsonl").read_text(encoding="utf-8")
            self.assertNotIn("CANARY", written)

    def test_workspace_derivation_commonpath_and_eval_traffic(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            brain = Path(tmp) / "brain"
            # 1. File paths under two subdirs -> pure commonpath workspace
            _write_sess(
                brain,
                PARENT,
                [
                    {
                        "type": "PLANNER_RESPONSE",
                        "created_at": "2026-12-20T10:00:00.000Z",
                        "tool_calls": [
                            {"name": "read_file", "args": {"Path": '"/tmp/lsrpc.sh"'}},
                            {
                                "name": "read_file",
                                "args": {"Path": '"/Users/d/dev/myrepo/src/a.py"'},
                            },
                            {
                                "name": "read_file",
                                "args": {"Path": '"/Users/d/dev/myrepo/tests/b.py"'},
                            },
                        ],
                    }
                ],
            )
            # 2. Explicit Cwd under /tmp -> eval traffic
            _write_sess(
                brain,
                EVAL_ID,
                [
                    {
                        "type": "PLANNER_RESPONSE",
                        "created_at": "2026-12-20T10:00:00.000Z",
                        "tool_calls": [
                            {
                                "name": "run_command",
                                "args": {"CommandLine": '"ls"', "Cwd": '"/tmp/eval-run"'},
                            }
                        ],
                    }
                ],
            )
            # 3. No paths at all -> deterministic OTHER sentinel
            _write_sess(
                brain,
                OTHER_ID,
                [{"type": "USER_INPUT", "created_at": "2026-12-20T10:00:00.000Z", "content": "hi"}],
            )
            label, root, _ = derive_session_workspace(brain / PARENT)
            self.assertEqual((label, root), ("myrepo", "/Users/d/dev/myrepo"))

            refs = find_antigravity_sessions(brain, 100)
            assert isinstance(refs, list)
            by_id = {r.session_id: r for r in refs}
            self.assertEqual(by_id[PARENT].skip_reason, "")  # /tmp/lsrpc.sh did NOT trigger eval
            self.assertEqual(by_id[EVAL_ID].skip_reason, "eval traffic")
            self.assertEqual(by_id[OTHER_ID].skip_reason, "")
            other_data = read_antigravity_session(
                by_id[OTHER_ID], LINES_PER_FILE_MAX, FILE_BYTES_MAX
            )
            assert not isinstance(other_data, Skip)
            self.assertIsNone(check_session(other_data))
            self.assertEqual(other_data.session.workspace_label, OTHER)
            self.assertEqual(other_data.session.workspace_hash, short_hash(OTHER))


if __name__ == "__main__":
    unittest.main()
