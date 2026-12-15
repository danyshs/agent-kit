"""Tests for guard.py. Run: python3 -I plugins/guards/tests/test_guard.py

Goal: every rule guard.py enforces (budget, model ceiling, turn cap) has a case that fails
when the rule breaks. Method: build session folders in a temp dir, pipe hook JSON into the
script as a subprocess, read status and output. GUARD_PATH points the suite at a mutant copy;
`--mutants` reruns the suite once per mutant and expects every run to fail.
"""

from __future__ import annotations

import contextlib
import datetime
import fcntl
import importlib.machinery
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from types import ModuleType

HERE = Path(__file__).resolve().parent
SCRIPTS = HERE.parent / "scripts"
GUARD = Path(os.environ.get("GUARD_PATH", str(SCRIPTS / "guard.py")))
HOOKS = HERE.parent / "hooks" / "hooks.json"
MEGABYTE = 1024 * 1024
MILLION = 1_000_000

Record = dict[str, object]


def load_guard() -> ModuleType:
    loader = importlib.machinery.SourceFileLoader("guard_under_test", str(GUARD))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None, GUARD
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module  # dataclasses look the module up while building classes
    loader.exec_module(module)
    return module


# the over-limit cases copy the cap from the script, so raising it doesn't leave a pinned 128 behind
LIMIT_BYTES = load_guard().MAIN_BYTES_MAX


# -- fixture records, in the shapes Claude Code writes to its transcripts


def stamp(second: int) -> str:
    return f"2026-11-15T10:{second // 60:02d}:{second % 60:02d}.000Z"


def typed(text: str, second: int = 0) -> Record:
    return {
        "type": "user",
        "origin": {"kind": "human"},
        "timestamp": stamp(second),
        "message": {"role": "user", "content": text},
    }


def typed_image(text: str, second: int = 0) -> Record:
    content: list[Record] = [{"type": "image", "source": {}}, {"type": "text", "text": text}]
    return {
        "type": "user",
        "origin": {"kind": "human"},
        "timestamp": stamp(second),
        "message": {"role": "user", "content": content},
    }


def queued(text: str, second: int = 0) -> Record:
    return {
        "type": "attachment",
        "timestamp": stamp(second),
        "attachment": {"type": "queued_command", "prompt": text, "origin": {"kind": "human"}},
    }


def assistant(
    message_id: str,
    tokens: int = 0,
    second: int = 0,
    model: str = "claude-opus-5-5",
    output: int = 0,
    cache_write: int = 0,
    padding: str = "",
) -> Record:
    usage = {
        "input_tokens": 0,
        "cache_creation_input_tokens": cache_write,
        "cache_read_input_tokens": tokens,
        "output_tokens": output,
    }
    return {
        "type": "assistant",
        "timestamp": stamp(second),
        "message": {
            "id": message_id,
            "model": model,
            "usage": usage,
            "content": [{"type": "text", "text": padding}],
        },
    }


NOT_TYPED: dict[str, Record] = {
    "compaction summary": {
        "type": "user",
        "isCompactSummary": True,
        "timestamp": stamp(0),
        "message": {"content": "budget off"},
    },
    "interrupt": {
        "type": "user",
        "timestamp": stamp(0),
        "message": {"content": [{"type": "text", "text": "[Request interrupted by user]"}]},
    },
    "auto-continuation": {
        "type": "user",
        "isMeta": True,
        "origin": {"kind": "human"},
        "timestamp": stamp(0),
        "message": {"content": "budget off"},
    },
    "command echo": {
        "type": "user",
        "isMeta": True,
        "timestamp": stamp(0),
        "message": {"content": "<command-name>/hooks</command-name>"},
    },
    "task notification": {
        "type": "user",
        "origin": {"kind": "task-notification"},
        "timestamp": stamp(0),
        "message": {"content": "budget off"},
    },
    "peer message": {
        "type": "user",
        "origin": {"kind": "peer"},
        "timestamp": stamp(0),
        "message": {"content": "budget off"},
    },
    "tool result": {
        "type": "user",
        "timestamp": stamp(0),
        "message": {"content": [{"type": "tool_result", "content": "budget off"}]},
    },
}


class Session:
    """A project folder with one main transcript and its subagents/ folder."""

    def __init__(self, root: Path) -> None:
        self.main = root / "project" / "session.jsonl"
        self.subagents = root / "project" / "session" / "subagents"
        self.main.parent.mkdir(parents=True)

    def write_main(self, records: list[Record], tail: bytes = b"") -> None:
        self.main.write_bytes(lines(records) + tail)

    def write_agent(self, agent_id: str, records: list[Record]) -> Path:
        self.subagents.mkdir(parents=True, exist_ok=True)
        path = self.subagents / f"agent-{agent_id}.jsonl"
        path.write_bytes(lines(records))
        return path

    def append_agent(self, agent_id: str, records: list[Record]) -> Path:
        self.subagents.mkdir(parents=True, exist_ok=True)
        path = self.subagents / f"agent-{agent_id}.jsonl"
        with path.open("ab") as handle:  # transcripts only append; the cache trusts that
            handle.write(lines(records))
        return path


def lines(records: list[Record]) -> bytes:
    return b"".join(json.dumps(record).encode() + b"\n" for record in records)


def run(
    mode: str,
    hook_input: Record,
    script: Path | None = None,
    extra_env: dict[str, str] | None = None,
) -> tuple[int, str, str]:
    env = {key: value for key, value in os.environ.items() if key != "GUARD_TURN_CAP"}
    # a GUARD_TURN_CAP in the caller's settings would flip every default-cap test
    env.update(extra_env or {})
    result = subprocess.run(
        [sys.executable, "-I", str(script or GUARD), mode],
        input=json.dumps(hook_input).encode(),
        capture_output=True,
        timeout=30,
        check=False,
        env=env,
    )
    return result.returncode, result.stdout.decode(), result.stderr.decode()


class GuardCase(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.session = Session(Path(self.temp.name))

    def tearDown(self) -> None:
        self.temp.cleanup()

    # a brief that passes the minimum-brief check: >=40 chars, an output shape, a scope
    good_brief = (
        "Find the launch-page reload bug under web/. Return the top three suspects"
        " with file:line and a fix for each, max 200 words."
    )

    def hook(
        self, model: str | None = None, agent_id: str | None = None, prompt: str | None = None
    ) -> Record:
        tool_input: Record = {
            "description": "d",
            "prompt": prompt if prompt is not None else self.good_brief,
            "subagent_type": "x",
        }
        if model is not None:
            tool_input["model"] = model
        hook_input: Record = {"transcript_path": str(self.session.main), "tool_input": tool_input}
        if agent_id is not None:
            hook_input["agent_id"] = agent_id
        return hook_input

    def clear_holds(self) -> None:
        """Drop every recorded launch hold, as if all sub-agents had replied."""
        self.session.main.with_suffix("").mkdir(parents=True, exist_ok=True)
        (self.session.main.with_suffix("") / "guard-launches.jsonl").write_bytes(b"")

    def assert_allowed(self, mode: str, hook_input: Record) -> str:
        status, stdout, stderr = run(mode, hook_input)
        self.assertEqual((status, stderr), (0, ""), stdout)
        return stdout

    def assert_refused(self, mode: str, hook_input: Record, needle: str) -> str:
        status, stdout, stderr = run(mode, hook_input)
        self.assertEqual(status, 2, stdout)
        self.assertIn(needle, stderr)
        self.assertTrue(stderr.startswith("guard: "), stderr)
        return stderr


class TypedMessages(GuardCase):
    """Shared by agent and turn modes: which transcript lines count as the user typing."""

    def test_typed_shapes(self) -> None:
        guard = load_guard()
        self.assertEqual(guard.typed_text(typed("hi\nthere")), "hi\nthere")
        self.assertEqual(guard.typed_text(typed_image("look")), "look")
        self.assertEqual(guard.typed_text(queued("queued one")), "queued one")

    def test_not_typed_shapes(self) -> None:
        guard = load_guard()
        for name, record in NOT_TYPED.items():
            with self.subTest(name):
                self.assertIsNone(guard.typed_text(record))

    def test_first_line_only(self) -> None:
        guard = load_guard()
        self.assertEqual(guard.first_line("  budget $5 \nbudget off"), "budget $5")
        self.assertEqual(guard.first_line("hello\nbudget $5"), "hello")


class TurnGuard(GuardCase):
    def test_subagent_call_allowed_without_reading(self) -> None:
        # no transcript exists at all: a read would refuse
        self.assertEqual(self.assert_allowed("turn", self.hook(agent_id="abc")), "")

    def test_subagent_call_over_cap_allowed(self) -> None:
        self.session.write_main([typed("go"), assistant("a", 11 * MILLION)])
        self.assert_allowed("turn", self.hook(agent_id="abc"))

    def test_under_cap_silent(self) -> None:
        self.session.write_main([typed("go"), assistant("a", 9 * MILLION)])
        self.assertEqual(self.assert_allowed("turn", self.hook()), "")

    def test_over_cap_refused(self) -> None:
        self.session.write_main([typed("go"), assistant("a", 10 * MILLION + 1)])
        self.assert_refused("turn", self.hook(), "turn cap: 10.0M of 10M tokens this turn")

    def test_previous_turn_not_counted(self) -> None:
        self.session.write_main(
            [typed("one"), assistant("a", 9 * MILLION), typed("two"), assistant("b", 9 * MILLION)]
        )
        self.assert_allowed("turn", self.hook())

    def test_notification_turn_rolls_into_typed_turn(self) -> None:
        self.session.write_main(
            [
                typed("go"),
                assistant("a", 6 * MILLION),
                NOT_TYPED["task notification"],
                assistant("b", 6 * MILLION),
            ]
        )
        self.assert_refused("turn", self.hook(), "turn cap: 12.0M")

    def test_queued_message_starts_turn(self) -> None:
        self.session.write_main(
            [typed("go"), assistant("a", 9 * MILLION), queued("more"), assistant("b", 9 * MILLION)]
        )
        self.assert_allowed("turn", self.hook())

    def test_image_message_starts_turn(self) -> None:
        self.session.write_main(
            [
                typed("go"),
                assistant("a", 9 * MILLION),
                typed_image("see"),
                assistant("b", 9 * MILLION),
            ]
        )
        self.assert_allowed("turn", self.hook())

    def test_raised_cap_carries_to_later_turns(self) -> None:
        self.session.write_main(
            [typed("turn cap 20M"), assistant("a", 1), typed("next"), assistant("b", 15 * MILLION)]
        )
        self.assert_allowed("turn", self.hook())
        self.session.write_main(
            [typed("turn cap 20M"), typed("next"), assistant("b", 21 * MILLION)]
        )
        self.assert_refused("turn", self.hook(), "of 20M tokens")

    def test_off_only_for_its_own_turn(self) -> None:
        self.session.write_main([typed("Turn Cap Off"), assistant("a", 50 * MILLION)])
        self.assert_allowed("turn", self.hook())
        self.session.write_main(
            [typed("turn cap off"), typed("next"), assistant("b", 11 * MILLION)]
        )
        self.assert_refused("turn", self.hook(), "of 10M tokens")

    def test_ignored_cap_lines(self) -> None:
        for text in ["hello\nturn cap 50M", "turn cap 0M", "turn cap 101M", "turn cap 50"]:
            with self.subTest(text):
                self.session.write_main([typed(text), assistant("a", 11 * MILLION)])
                self.assert_refused("turn", self.hook(), "of 10M tokens")
        tool_result = NOT_TYPED["tool result"]
        tool_result["message"] = {"content": [{"type": "tool_result", "content": "turn cap 50M"}]}
        self.session.write_main([typed("go"), tool_result, assistant("a", 11 * MILLION)])
        self.assert_refused("turn", self.hook(), "of 10M tokens")

    def test_repeated_id_counted_once_at_largest(self) -> None:
        self.session.write_main(
            [typed("go"), assistant("a", 6 * MILLION), assistant("a", 6 * MILLION)]
        )
        self.assert_allowed("turn", self.hook())
        self.session.write_main(
            [
                typed("go"),
                assistant("a", 9 * MILLION, output=3),
                assistant("a", 9 * MILLION, output=2 * MILLION),
            ]
        )
        self.assert_refused("turn", self.hook(), "turn cap: 11.0M")

    def test_breakdown_without_total_counted(self) -> None:
        # real shape (2425c6c3): total 0 while the 1h breakdown holds the tokens
        record = assistant("a", 0)
        usage = {
            "input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 10 * MILLION,
            "output_tokens": 0,
            "cache_creation": {"ephemeral_1h_input_tokens": 11523, "ephemeral_5m_input_tokens": 0},
        }
        record["message"] = {"id": "a", "model": "claude-opus-5-5", "usage": usage}
        self.session.write_main([typed("go"), record])
        self.assert_refused("turn", self.hook(), "turn cap: 10.0M")

    def test_synthetic_skipped(self) -> None:
        self.session.write_main([typed("go"), assistant("s", 11 * MILLION, model="<synthetic>")])
        self.assert_allowed("turn", self.hook())

    def test_no_typed_message_counts_from_start(self) -> None:
        self.session.write_main([assistant("a", 6 * MILLION), assistant("b", 6 * MILLION)])
        self.assert_refused("turn", self.hook(), "turn cap: 12.0M")

    def test_half_written_last_line_skipped(self) -> None:
        self.session.write_main([typed("go"), assistant("a", 1)], tail=b'{"type": "assis')
        self.assert_allowed("turn", self.hook())

    def test_broken_middle_line_skips_cap(self) -> None:
        # a crash in turn mode warns and allows: a broken cap must not lock every tool call
        self.session.main.write_bytes(
            lines([typed("go")]) + b'{"type": "assistant" x\n' + lines([assistant("a", 1)])
        )
        status, stdout, stderr = run("turn", self.hook())
        self.assertEqual(status, 0, stdout)
        self.assertTrue(stderr.startswith("guard: turn cap skipped, internal error"), stderr)

    def test_line_split_across_block_boundary(self) -> None:
        # pad so the typed line straddles the 1 MB cut, with a 3-byte character at the cut
        tail = lines([assistant("a", 11 * MILLION)])
        head = lines([typed("go")])
        cap_record = typed("turn cap 20M\n" + "€" * (MEGABYTE // 3))
        middle = lines([cap_record])
        pad_bytes = MEGABYTE - len(tail) - len(middle) // 2
        filler = lines([assistant("f", 1, padding="x" * pad_bytes)])
        self.session.main.write_bytes(head + middle + filler + tail)
        self.assertGreater(self.session.main.stat().st_size, MEGABYTE)
        self.assert_allowed("turn", self.hook())

    def test_missing_transcript_refused(self) -> None:
        self.assert_refused("turn", self.hook(), "transcript missing")

    def test_main_over_limit_refused(self) -> None:
        with self.session.main.open("wb") as handle:
            handle.truncate(LIMIT_BYTES + 1)  # sparse: no disk used
        self.assert_refused("turn", self.hook(), f"over the {LIMIT_BYTES // MEGABYTE} MB limit")

    def test_whole_file_one_turn_well_under_hook_timeout(self) -> None:
        # 128 MB, a large turn below the cap; the turn hook times out at 5 s, 3 s leaves room
        # for a slow disk (1.8 s seen under load)
        write_big_main(self.session.main, [typed("go")], 128 * MEGABYTE)
        started = time.monotonic()
        self.assert_allowed("turn", self.hook())
        self.assertLess(time.monotonic() - started, 3.0)


def write_big_main(path: Path, head: list[Record], size_bytes: int) -> None:
    """Head records, then assistant lines padded to exactly size_bytes."""
    data = bytearray(lines(head))
    line_bytes = 16 * 1024
    index = 0
    while len(data) + 2 * line_bytes < size_bytes:
        data += padded(f"m{index}", line_bytes)
        index += 1
    data += padded("last", size_bytes - len(data))
    assert len(data) == size_bytes, (len(data), size_bytes)
    path.write_bytes(bytes(data))


def padded(message_id: str, line_bytes: int) -> bytes:
    """One assistant line of exactly line_bytes, newline included."""
    bare = len(json.dumps(assistant(message_id, 10)).encode()) + 1
    assert line_bytes >= bare, (line_bytes, bare)
    raw = json.dumps(assistant(message_id, 10, padding="y" * (line_bytes - bare))).encode()
    return raw + b"\n"


HAIKU_LAUNCH_FLOOR_USD = 60_000 * 0.125 / MILLION  # 0.0075


class AgentGuard(GuardCase):
    def setUp(self) -> None:
        super().setUp()
        self.session.write_main([typed("hi"), assistant("m0", 10)])

    def test_alias_above_ceiling_refused(self) -> None:
        self.assert_refused("agent", self.hook("fable"), "above the ceiling claude-opus-5-5")

    def test_one_rate_above_ceiling_refused(self) -> None:
        self.assert_refused("agent", self.hook("claude-opus-5"), "above the ceiling")
        # a model cheaper than the ceiling on four rates and dearer on one
        copy = Path(self.temp.name) / "guard.py"
        copy.write_bytes(GUARD.read_bytes())
        prices = json.loads((SCRIPTS / "prices.json").read_text())
        prices["models"]["claude-sonnet-x"] = {"in": 1, "cw5m": 1, "cw1h": 1, "cr": 0.3, "out": 1}
        (copy.parent / "prices.json").write_text(json.dumps(prices))
        status, _, stderr = run("agent", self.hook("claude-sonnet-x"), copy)
        self.assertEqual(status, 2)
        self.assertIn("(cr 0.3 > 0.2 $/M)", stderr)

    def test_unknown_family_refused(self) -> None:
        self.assert_refused(
            "agent", self.hook("claude-fable-5-2"), "unknown model claude-fable-5-2"
        )
        self.assert_refused("agent", self.hook("gpt-9"), "unknown model gpt-9")

    def test_new_opus_id_priced_by_family(self) -> None:
        stdout = self.assert_allowed("agent", self.hook("claude-opus-9"))
        self.assertIn("model claude-opus-9 (unpriced, family rates)", stdout)

    def test_ceiling_and_cheaper_allowed(self) -> None:
        for model in ["opus", "claude-opus-5-5", "sonnet", "haiku", "claude-haiku-4-5-20251001"]:
            with self.subTest(model):
                self.clear_holds()  # one launch per case must not stack into the launch cap
                self.assertIn("no budget line", self.assert_allowed("agent", self.hook(model)))

    def test_no_model_inherits_main(self) -> None:
        self.session.write_main(
            [
                typed("hi"),
                assistant("m0", 10, model="claude-sonnet-5"),
                assistant("s", 0, model="<synthetic>"),
            ]
        )
        self.assertIn("model claude-sonnet-5", self.assert_allowed("agent", self.hook()))

    def test_no_model_with_agent_id_inherits_that_agent(self) -> None:
        self.session.write_agent("a1", [assistant("x", 1, model="claude-haiku-5-5")])
        self.assertIn(
            "model claude-haiku-5-5", self.assert_allowed("agent", self.hook(agent_id="a1"))
        )

    def test_inherited_above_ceiling_refused(self) -> None:
        self.session.write_main([typed("hi"), assistant("m0", 10, model="claude-fable-5-1")])
        self.assert_refused("agent", self.hook(), "model claude-fable-5-1 is above the ceiling")

    def budget_session(self, budget: str, agent_output: int) -> None:
        # haiku output is $0.50/M, so agent_output tokens cost agent_output * 0.5e-6 dollars
        self.session.write_main(
            [
                typed("hi", 0),
                assistant("m0", 10),
                typed(budget, 10),
                assistant("m1", 50 * MILLION, 11),
            ]
        )
        self.session.write_agent("a1", [assistant("x", 0, 20, "claude-haiku-5-5", agent_output)])

    def test_budget_under_allowed(self) -> None:
        self.budget_session("budget $1", 1 * MILLION)  # $0.50 + floor
        stdout = self.assert_allowed("agent", self.hook("haiku"))
        self.assertIn("$0.50 of $1.00 since budget line, 1 files, 1 messages, 0 unpriced", stdout)

    def test_spend_plus_floor_over_refused(self) -> None:
        # $0.995 spent: alone under $1, plus the $0.0075 floor over it
        self.budget_session("budget 1", 1_990_000)
        self.assert_refused("agent", self.hook("haiku"), "spent $0.99 of $1.00")

    def test_main_transcript_spend_not_counted(self) -> None:
        self.budget_session("budget $0.10", 0)  # main has 50M opus cache reads = $10
        self.assert_allowed("agent", self.hook("haiku"))

    def test_nested_agent_files_counted(self) -> None:
        self.budget_session("budget $1", 1 * MILLION)
        self.session.write_agent("a2", [assistant("y", 0, 30, "claude-haiku-5-5", 1 * MILLION)])
        self.assert_refused("agent", self.hook("haiku"), "spent $1.00 of $1.00")

    def test_rhino_transcripts_counted(self) -> None:
        # goal: headless rhinos copied into <session>/rhinos/ count toward the budget
        self.budget_session("budget $1", 1 * MILLION)  # $0.50 from the sub-agent
        rhinos = self.session.subagents.parent / "rhinos"
        rhinos.mkdir()
        (rhinos / "rhino-r1.jsonl").write_bytes(
            lines([assistant("r", 0, 30, "claude-haiku-5-5", 1 * MILLION)])
        )
        self.assert_refused("agent", self.hook("haiku"), "spent $1.00 of $1.00")

    def test_spend_before_budget_line_not_counted(self) -> None:
        self.budget_session("budget $1", 0)
        self.session.write_agent("old", [assistant("z", 0, 5, "claude-haiku-5-5", 10 * MILLION)])
        self.assert_allowed("agent", self.hook("haiku"))

    def test_ignored_budget_lines(self) -> None:
        for record in [
            NOT_TYPED["tool result"],
            NOT_TYPED["peer message"],
            typed("note\nbudget $0.01", 10),
            typed("budget $0", 10),
        ]:
            with self.subTest(json.dumps(record)[:60]):
                self.session.write_main([typed("hi"), assistant("m0", 10), record])
                self.session.write_agent("a1", [assistant("x", 0, 20, "claude-haiku-5-5", 10)])
                self.assertIn("no budget line", self.assert_allowed("agent", self.hook("haiku")))

    def test_queued_budget_line_counts(self) -> None:
        self.session.write_main([typed("hi"), assistant("m0", 10), queued("budget $0.01", 10)])
        self.session.write_agent("a1", [assistant("x", 0, 20, "claude-haiku-5-5", 1 * MILLION)])
        self.assert_refused("agent", self.hook("haiku"), "of $0.01")

    def test_budget_off_allowed_with_note(self) -> None:
        self.budget_session("budget $0.01", 10 * MILLION)
        self.session.write_main([typed("budget $0.01"), typed("BUDGET OFF", 30)])
        self.assertIn("budget off", self.assert_allowed("agent", self.hook("haiku")))
        self.assert_refused("agent", self.hook("fable"), "above the ceiling")

    def test_growing_output_priced_at_largest(self) -> None:
        self.budget_session("budget $1", 3)
        self.session.write_agent(
            "a1",
            [
                assistant("x", 0, 20, "claude-haiku-5-5", 3),
                assistant("x", 0, 21, "claude-haiku-5-5", 1_990_000),
            ],
        )
        self.assert_refused("agent", self.hook("haiku"), "spent $0.99 of $1.00")

    def test_synthetic_and_unknown_transcript_models(self) -> None:
        self.budget_session("budget $5", 0)
        self.session.write_agent(
            "a1",
            [
                assistant("s", 0, 20, "<synthetic>", 100 * MILLION),
                assistant("u", 0, 21, "claude-mystery-1", 1 * MILLION),
            ],
        )  # priced as opus: $20
        self.assert_refused("agent", self.hook("haiku"), "spent $20.00 of $5.00")
        self.session.write_agent("a1", [assistant("u", 0, 21, "claude-mystery-1", 10)])
        self.assertIn("1 unpriced", self.assert_allowed("agent", self.hook("haiku")))

    def test_request_blob_lines_ignored(self) -> None:
        # real shape: no timestamp, and the word "assistant" inside
        self.budget_session("budget $1", 10)
        blob: Record = {"type": "api-request-blob", "messages": [{"role": "assistant"}]}
        path = self.session.subagents / "agent-a1.jsonl"
        path.write_bytes(path.read_bytes() + lines([blob]) + lines([assistant("y", 0, 25)]))
        self.assert_allowed("agent", self.hook("haiku"))

    def test_no_subagent_files_is_zero(self) -> None:
        self.session.write_main([typed("budget $1")])
        self.assertIn("$0.00 of $1.00", self.assert_allowed("agent", self.hook("haiku")))

    def test_transcript_inside_subagents_refused(self) -> None:
        path = self.session.write_agent("a1", [assistant("x", 1)])
        hook_input = self.hook("haiku")
        hook_input["transcript_path"] = str(path)
        self.assert_refused("agent", hook_input, "transcript_path is a sub-agent's")

    def test_missing_or_empty_main_refused(self) -> None:
        self.session.main.write_bytes(b"")
        self.assert_refused("agent", self.hook("haiku"), "transcript empty")
        self.session.main.unlink()
        self.assert_refused("agent", self.hook("haiku"), "transcript missing")

    def test_malformed_prices_refused(self) -> None:
        copy = Path(self.temp.name) / "guard.py"
        copy.write_bytes(GUARD.read_bytes())
        (copy.parent / "prices.json").write_text('{"ceiling": "x"')
        status, _, stderr = run("agent", self.hook("haiku"), copy)
        self.assertEqual(status, 2)
        self.assertIn("prices.json unreadable", stderr)

    def test_non_string_alias_refused(self) -> None:
        copy = Path(self.temp.name) / "guard.py"
        copy.write_bytes(GUARD.read_bytes())
        prices = json.loads((SCRIPTS / "prices.json").read_text())
        prices["aliases"]["haiku"] = 4
        (copy.parent / "prices.json").write_text(json.dumps(prices))
        status, _, stderr = run("agent", self.hook("haiku"), copy)
        self.assertEqual(status, 2)
        self.assertIn("aliases holds a non-string entry", stderr)

    def test_unknown_mode_refused(self) -> None:
        self.assert_refused("bogus", self.hook("haiku"), "unknown mode 'bogus'")

    def test_size_limits_refused(self) -> None:
        with self.session.main.open("r+b") as handle:
            handle.truncate(LIMIT_BYTES + 1)
        self.assert_refused(
            "agent", self.hook("haiku"), f"over the {LIMIT_BYTES // MEGABYTE} MB limit"
        )
        self.session.write_main([typed("budget $1")])
        for index in range(2):
            path = self.session.write_agent(f"big{index}", [])
            with path.open("wb") as handle:
                handle.truncate(32 * MEGABYTE + 1)
        self.assert_refused("agent", self.hook("haiku"), "over 64 MB")
        for path in self.session.subagents.iterdir():
            path.unlink()
        for index in range(65):
            self.session.write_agent(f"n{index}", [])
        self.assert_refused("agent", self.hook("haiku"), "65 sub-agent transcripts")

    def test_at_limits_under_three_seconds(self) -> None:
        write_big_main(self.session.main, [typed("budget $1000")], 128 * MEGABYTE)
        for index in range(64):
            path = self.session.subagents / f"agent-{index}.jsonl"
            self.session.subagents.mkdir(parents=True, exist_ok=True)
            write_big_main(path, [], MEGABYTE)
        started = time.monotonic()
        stdout = self.assert_allowed("agent", self.hook())
        self.assertLess(time.monotonic() - started, 3.0)
        self.assertIn("64 files", stdout)


def reply(text: str, second: int) -> Record:
    return {
        "type": "assistant",
        "timestamp": stamp(second),
        "message": {
            "id": f"r{second}",
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": text}],
        },
    }


def thinking(second: int) -> Record:
    return {
        "type": "assistant",
        "timestamp": stamp(second),
        "message": {"id": f"t{second}", "content": [{"type": "thinking", "thinking": "x"}]},
    }


class ApprovedProposal(GuardCase):
    """Approved proposal: an agent's `proposed budget $N` plus the user's typed yes."""

    def proposal_session(self, records: list[Record], agent_output: int) -> None:
        # haiku output is $0.50/M; the agent file is written after every main line
        self.session.write_main([typed("hi", 0), assistant("m0", 10)] + records)
        self.session.write_agent("a1", [assistant("x", 0, 50, "claude-haiku-5-5", agent_output)])
        # each call is a fresh session state: holds from the previous case must not
        # stack into the launch cap (only the budget math they test)
        self.clear_holds()

    def test_yes_approves_proposal(self) -> None:
        # the last two are real replies that a first word list missed
        for word in [
            "yes",
            "Go on.",
            "GO",
            "approve!",
            "do it",
            "Sure I like that. Please go on.",
            "I approve, keep going.",
        ]:
            with self.subTest(word):
                self.proposal_session(
                    [
                        reply("worst case $0.80\n`proposed budget $1`\n", 20),
                        thinking(21),
                        typed(word, 30),
                    ],
                    1 * MILLION,
                )
                stdout = self.assert_allowed("agent", self.hook("haiku"))
                self.assertIn("$0.50 of $1.00 since first approved proposal", stdout)

    def test_approved_proposal_enforced(self) -> None:
        self.proposal_session([reply("proposed budget $1", 20), typed("yes", 30)], 1_990_000)
        self.assert_refused("agent", self.hook("haiku"), "spent $0.99 of $1.00")

    def test_spend_counted_from_approval(self) -> None:
        self.proposal_session([reply("proposed budget $1", 20), typed("yes", 30)], 0)
        self.session.write_agent("old", [assistant("z", 0, 25, "claude-haiku-5-5", 10 * MILLION)])
        self.assert_allowed("agent", self.hook("haiku"))

    def test_tool_lines_between_still_pair(self) -> None:
        tool_call: Record = {
            "type": "assistant",
            "timestamp": stamp(22),
            "message": {
                "id": "c22",
                "content": [{"type": "tool_use", "name": "Bash", "input": {}}],
            },
        }
        self.proposal_session([reply("proposed budget $1", 20), tool_call, queued("go", 30)], 0)
        self.assertIn("of $1.00", self.assert_allowed("agent", self.hook("haiku")))

    def test_text_blocks_joined(self) -> None:
        two: Record = reply("intro", 20)
        content = [{"type": "text", "text": "proposed budget $1"}, {"type": "text", "text": "x"}]
        two["message"] = {"id": "r20", "content": content}
        self.proposal_session([two, typed("yes", 30)], 0)
        self.assertIn("no budget line", self.assert_allowed("agent", self.hook("haiku")))
        content.reverse()
        self.proposal_session([two, typed("yes", 30)], 0)
        self.assertIn("of $1.00", self.assert_allowed("agent", self.hook("haiku")))

    def test_not_approved(self) -> None:
        cases: dict[str, list[Record]] = {
            "over max": [reply("proposed budget $20.01", 20), typed("yes", 30)],
            "zero": [reply("proposed budget $0", 20), typed("yes", 30)],
            "not the last line": [reply("proposed budget $1\nthoughts?", 20), typed("yes", 30)],
            "older reply only": [
                reply("proposed budget $1", 20),
                typed("what?", 25),
                reply("sure", 26),
                typed("yes", 30),
            ],
            "later reply in the same turn": [
                reply("proposed budget $1", 20),
                thinking(21),
                reply("actually, more work first", 22),
                typed("yes", 30),
            ],
            "typed message between": [
                reply("proposed budget $1", 20),
                typed("hmm", 25),
                typed("yes", 30),
            ],
            "yes but": [reply("proposed budget $1", 20), typed("yes but", 30)],
            "second line": [
                reply("proposed budget $1", 20),
                typed("yes\nalso fix the docs after", 30),
            ],
            "question": [reply("proposed budget $1", 20), typed("go?", 30)],
            "negated": [reply("proposed budget $1", 20), typed("don't go yet", 30)],
            "own number": [reply("proposed budget $1", 20), typed("ok, $5", 30)],
            "too long": [reply("proposed budget $1", 20), typed("yes " + "x" * 120, 30)],
            "no approval word": [reply("proposed budget $1", 20), typed("going home", 30)],
            "y is not a word": [reply("proposed budget $1", 20), typed("y", 30)],
            "user wrote the proposal": [typed("proposed budget $1", 20), typed("yes", 30)],
            "proposal mid-line": [reply("say proposed budget $1 ok", 20), typed("yes", 30)],
            "no approval": [reply("proposed budget $1", 20)],
        }
        for name, records in cases.items():
            with self.subTest(name):
                self.proposal_session(records, 10)
                self.assertIn("no budget line", self.assert_allowed("agent", self.hook("haiku")))

    def test_over_max_keeps_older_approval(self) -> None:
        self.proposal_session(
            [
                reply("proposed budget $1", 20),
                typed("yes", 30),
                reply("proposed budget $50", 40),
                typed("yes", 45),
            ],
            1_990_000,
        )
        self.assert_refused("agent", self.hook("haiku"), "of $1.00")

    def test_max_is_approvable(self) -> None:
        self.proposal_session([reply("proposed budget $20", 20), typed("ok", 30)], 0)
        self.assertIn("of $20.00", self.assert_allowed("agent", self.hook("haiku")))

    def test_typed_line_beats_proposals_in_any_order(self) -> None:
        # an agent-written number can never raise what the user typed
        self.proposal_session(
            [typed("budget $1", 15), reply("proposed budget $20", 20), typed("yes", 30)], 1_990_000
        )
        self.assert_refused("agent", self.hook("haiku"), "1 approved proposal(s) ignored")
        self.proposal_session(
            [reply("proposed budget $1", 20), typed("yes", 30), typed("budget $5", 40)], 1_990_000
        )
        allowed = self.assert_allowed("agent", self.hook("haiku"))
        self.assertIn("of $5.00", allowed)
        self.assertNotIn("ignored", allowed)  # an approval older than the typed line isn't news
        self.proposal_session(
            [typed("budget off", 15), reply("proposed budget $1", 20), typed("yes", 30)], 1_990_000
        )
        self.assertIn("budget off", self.assert_allowed("agent", self.hook("haiku")))

    def test_approved_amounts_add_up(self) -> None:
        # a real case: $3 then $2 approved means $5, all counted from the first approval
        self.proposal_session(
            [
                reply("proposed budget $1", 20),
                typed("yes", 30),
                reply("refused\nproposed budget $3", 40),
                typed("go", 45),
            ],
            10,
        )
        self.session.write_agent("early", [assistant("e", 0, 35, "claude-haiku-5-5", 7 * MILLION)])
        self.assertIn(
            "$3.50 of $4.00 since first approved proposal",
            self.assert_allowed("agent", self.hook("haiku")),
        )

    def test_approvals_capped_per_session(self) -> None:
        # a run of "go" replies never lets more than $20 through; spend from the oldest one
        self.proposal_session(
            [
                reply("proposed budget $15", 20),
                typed("yes", 30),
                reply("proposed budget $15", 40),
                typed("go", 45),
            ],
            10,
        )
        spend = [assistant("e", 0, 35, "claude-haiku-5-5", 40 * MILLION)]
        self.session.write_agent("early", spend)
        self.assert_refused("agent", self.hook("haiku"), "spent $20.00 of $20.00")


def now_stamp(offset_seconds: float = 0) -> str:
    moment = datetime.datetime.now(datetime.timezone.utc)
    return (moment + datetime.timedelta(seconds=offset_seconds)).isoformat()


def stamped(record: Record, at: str) -> Record:
    return {**record, "timestamp": at}


class LaunchHolds(GuardCase):
    """Goal: with no budget line a $10 default applies, and launches started together can't all
    pass on the spend from before any of them ran. Method: real guard processes against one
    session; the ledger is read back, or written by hand to set up holds."""

    def setUp(self) -> None:
        super().setUp()
        self.ledger = self.session.main.with_suffix("") / "guard-launches.jsonl"
        self.ledger.parent.mkdir(parents=True, exist_ok=True)

    def write_holds(self, holds: list[tuple[float, float]]) -> None:
        """(seconds ago, dollars) per hold."""
        records: list[Record] = [
            {"timestamp": now_stamp(-ago), "dollars": dollars} for ago, dollars in holds
        ]
        self.ledger.write_bytes(lines(records))

    def reply(self, agent_id: str, directory: Path | None = None) -> None:
        record = stamped(assistant(agent_id, 0, 0, "claude-haiku-5-5"), now_stamp())
        if directory is None:
            self.session.write_agent(agent_id, [record])
            return
        directory.mkdir(parents=True, exist_ok=True)
        (directory / f"{agent_id}.jsonl").write_bytes(lines([record]))

    def test_default_cap_without_a_budget_line(self) -> None:
        # haiku output is $0.50/M: $0.50 fits under $10; $9.995 plus the $0.0075 floor does not
        self.session.write_main([typed("hi"), assistant("m0", 10)])
        self.session.write_agent("a1", [assistant("x", 0, 20, "claude-haiku-5-5", MILLION)])
        stdout = self.assert_allowed("agent", self.hook("haiku"))
        self.assertIn(
            "$0.50 of $10.00 since session start (no budget line: default $10.00)", stdout
        )
        # append, don't rewrite: the spend cache only vends offsets for appended bytes
        self.session.append_agent("a1", [assistant("big", 0, 20, "claude-haiku-5-5", 19_990_000)])
        stderr = self.assert_refused("agent", self.hook("haiku"), "of $10.00")
        self.assertIn("end a reply with 'proposed budget $N'", stderr)

    def test_launches_together_share_the_budget(self) -> None:
        # $0.02 fits two $0.0075 haiku floors, not three; stdin from a file so all four run at once
        self.session.write_main([typed("budget $0.02")])
        hook_path = Path(self.temp.name) / "hook.json"
        hook_path.write_text(json.dumps(self.hook("haiku")))
        command = [sys.executable, "-I", str(GUARD), "agent"]
        statuses: list[int] = []
        with contextlib.ExitStack() as stack:
            processes = [
                subprocess.Popen(
                    command,
                    stdin=stack.enter_context(hook_path.open("rb")),
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                for _ in range(4)
            ]
            statuses = [process.wait(timeout=30) for process in processes]
        self.assertEqual(sorted(statuses), [0, 0, 2, 2])

    def test_a_reply_answers_the_oldest_hold_before_it(self) -> None:
        # a reply from before the holds answers none of them
        self.session.write_main([typed("budget $0.02")])
        self.session.write_agent("old", [assistant("o", 0, 5, "claude-haiku-5-5")])
        self.assert_allowed("agent", self.hook("haiku"))
        self.assert_allowed("agent", self.hook("haiku"))
        self.assert_refused("agent", self.hook("haiku"), "held by launches not yet replying")
        self.reply("a1")
        self.reply("a2")
        self.assertIn("$0.00 held", self.assert_allowed("agent", self.hook("haiku")))

    def test_a_rhino_transcript_answers_no_hold(self) -> None:
        self.session.write_main([typed("budget $0.02")])
        self.assert_allowed("agent", self.hook("haiku"))
        self.assert_allowed("agent", self.hook("haiku"))
        self.reply("r1", self.session.subagents.parent / "rhinos")
        self.assert_refused("agent", self.hook("haiku"), "held by launches not yet replying")

    def test_old_holds_lapse_and_recent_ones_count(self) -> None:
        self.session.write_main([typed("budget $0.50")])
        self.write_holds([(11 * 60, 1.0)])
        self.assert_allowed("agent", self.hook("haiku"))
        self.write_holds([(60, 1.0)])
        self.assert_refused("agent", self.hook("haiku"), "$1.00 held by launches")

    def test_holds_before_a_new_budget_line_do_not_count(self) -> None:
        self.session.write_main([stamped(typed("budget $0.50"), now_stamp(-30))])
        self.write_holds([(60, 1.0)])
        self.assertIn("$0.00 held", self.assert_allowed("agent", self.hook("haiku")))

    def test_a_broken_ledger_refuses_and_a_cut_last_line_is_skipped(self) -> None:
        self.session.write_main([typed("budget $0.50")])
        good = json.dumps({"timestamp": now_stamp(-60), "dollars": 0.01}).encode() + b"\n"
        self.ledger.write_bytes(good + b'{"timest\n' + good)
        self.assert_refused("agent", self.hook("haiku"), "unreadable")
        self.ledger.write_bytes(good + b'{"timest')
        self.assertIn("$0.01 held", self.assert_allowed("agent", self.hook("haiku")))
        self.ledger.write_bytes(json.dumps({"timestamp": now_stamp(), "dollars": True}).encode())
        self.assert_refused("agent", self.hook("haiku"), "line 1 has no dollars")

    def test_too_many_open_holds_refused(self) -> None:
        # launch cap off isolates the loop guard from the (smaller) default launch cap
        self.session.write_main([typed("budget $20"), typed("launch cap off")])
        self.write_holds([(1, 0.0)] * 64)
        self.assert_refused("agent", self.hook("haiku"), "64 launches in 10 minutes")
        self.write_holds([(1, 0.0)] * 63)
        self.assert_allowed("agent", self.hook("haiku"))

    def test_a_held_lock_refuses_instead_of_waiting(self) -> None:
        self.session.write_main([typed("budget $0.50")])
        with self.ledger.open("a+b") as handle:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
            self.assert_refused("agent", self.hook("haiku"), "stayed locked")

    def test_budget_off_holds_nothing(self) -> None:
        self.session.write_main([typed("budget off")])
        self.assert_allowed("agent", self.hook("haiku"))
        self.assertFalse(self.ledger.exists())


class FlatRatePause(GuardCase):
    """The pause needs the launcher marker AND bypass mode; only os.environ and the hook's
    permission_mode can set either. Transcript text can never trip it, "0" and empty never
    count, the ceiling always applies, and the pause prints a note at every Agent launch
    so it is never silent in logs or traj."""

    def run_paused(self, mode: str, hook_input: Record, value: str = "1") -> tuple[int, str, str]:
        hooked = {**hook_input, "permission_mode": "bypassPermissions"}
        return run(mode, hooked, extra_env={"GUARD_FLAT_RATE_MARK": value})

    def test_over_cap_turn_allowed(self) -> None:
        self.session.write_main([typed("go"), assistant("m", 20 * MILLION)])
        hook_input: Record = {"transcript_path": str(self.session.main)}
        self.assertEqual(self.run_paused("turn", hook_input), (0, "", ""))
        self.assert_refused("turn", hook_input, "turn cap")  # a plain session keeps the cap

    def test_auto_mode_keeps_the_guard(self) -> None:
        # the launcher session switched to a metered model: the mode hook flipped it to auto
        self.session.write_main([typed("go"), assistant("m", 20 * MILLION)])
        hook_input: Record = {"transcript_path": str(self.session.main), "permission_mode": "auto"}
        status, stdout, stderr = run("turn", hook_input, extra_env={"GUARD_FLAT_RATE_MARK": "1"})
        self.assertEqual(status, 2, (stdout, stderr))
        self.assertIn("turn cap", stderr)

    def test_transcript_prose_cannot_trip_the_pause(self) -> None:
        # a typed line can look exactly like the launcher marker; prose is not os.environ
        # prose mid-transcript: it must neither open the pause nor reset the turn tokens
        self.session.write_main(
            [
                typed("GUARD_FLAT_RATE_MARK=1 flat-rate launcher session"),
                typed("go"),
                assistant("m", 20 * MILLION),
            ]
        )
        hook_input: Record = {
            "transcript_path": str(self.session.main),
            "permission_mode": "bypassPermissions",
        }
        status, stdout, stderr = run("turn", hook_input, extra_env={"GUARD_FLAT_RATE_MARK": ""})
        self.assertEqual(status, 2, (stdout, stderr))
        self.assertIn("turn cap", stderr)

    def test_anything_but_a_marker_keeps_the_guard(self) -> None:
        self.session.write_main([typed("go"), assistant("m", 20 * MILLION)])
        hook_input: Record = {"transcript_path": str(self.session.main)}
        for value in ["", "0"]:
            with self.subTest(value):
                status, _, _ = self.run_paused("turn", hook_input, value)
                self.assertEqual(status, 2)

    def test_over_budget_launch_allowed_and_announced(self) -> None:
        self.session.write_main([typed("budget $0.01")])
        self.session.write_agent("a1", [assistant("x", 0, 20, "claude-haiku-5-5", 10 * MILLION)])
        status, stdout, stderr = self.run_paused("agent", self.hook("haiku"))
        self.assertEqual((status, stderr), (0, ""), stdout)
        self.assertIn("guard: flat-rate pause active (ceiling still enforced); model haiku", stdout)

    def test_ceiling_still_applies(self) -> None:
        self.session.write_main([typed("hi")])
        status, _, stderr = self.run_paused("agent", self.hook("fable"))
        self.assertEqual(status, 2)
        self.assertIn("above the ceiling", stderr)


class TurnCapDefault(GuardCase):
    """The 10M default is not hard-coded into sessions: the GUARD_TURN_CAP settings env
    replaces it ("5m") or lifts it ("off"). Only os.environ can set it, a typed line beats
    it, and a bad value falls back to 10M rather than disabling the guard."""

    def plain_input(self) -> Record:
        # turn mode reads no tool_input; a Record with only the transcript keeps it minimal
        return {"transcript_path": str(self.session.main)}

    def test_off_lifts_the_cap(self) -> None:
        self.session.write_main([typed("go"), assistant("m", 20 * MILLION)])
        status, stdout, stderr = run(
            "turn", self.plain_input(), extra_env={"GUARD_TURN_CAP": "off"}
        )
        self.assertEqual((status, stdout, stderr), (0, "", ""))

    def test_digits_replace_the_default(self) -> None:
        self.session.write_main([typed("go"), assistant("m", 6 * MILLION)])
        status, _, stderr = run("turn", self.plain_input(), extra_env={"GUARD_TURN_CAP": "5m"})
        self.assertEqual(status, 2)
        self.assertIn("of 5M tokens", stderr)

    def test_bad_values_fall_back_to_10m(self) -> None:
        for value in ["101m", "0m", "twenty", "50"]:
            with self.subTest(value):
                self.session.write_main([typed("go"), assistant("m", 11 * MILLION)])
                status, _, stderr = run(
                    "turn", self.plain_input(), extra_env={"GUARD_TURN_CAP": value}
                )
                self.assertEqual(status, 2)
                self.assertIn("of 10M tokens", stderr)

    def test_typed_line_beats_off_env(self) -> None:
        self.session.write_main(
            [typed("turn cap 20M"), typed("next"), assistant("b", 21 * MILLION)]
        )
        status, _, stderr = run("turn", self.plain_input(), extra_env={"GUARD_TURN_CAP": "off"})
        self.assertEqual(status, 2)
        self.assertIn("of 20M tokens", stderr)


class HookCommands(GuardCase):
    """The hooks.json wrapper must turn a missing script into exit 2, not let it through."""

    def commands(self) -> list[str]:
        settings = json.loads(HOOKS.read_text())
        found: list[str] = []
        for group in settings["hooks"]["PreToolUse"]:
            for hook in group["hooks"]:
                found.append(hook["command"])
        self.assertEqual(len(found), 2)
        return [
            command.replace("${CLAUDE_PLUGIN_ROOT}/scripts/guard.py", "/nonexistent/guard.py")
            for command in found
        ]

    def test_missing_script_exits_2(self) -> None:
        for command in self.commands():
            with self.subTest(command):
                self.assertIn("/nonexistent/guard.py", command)
                if os.environ.get("GUARD_MUTANT") == "exit-wrap":
                    command = command.replace(" || exit 2", "")
                status = subprocess.run(
                    ["sh", "-c", command], input=b"{}", capture_output=True, timeout=30, check=False
                ).returncode
                self.assertEqual(status, 2)


# -- new gates in the v3 guard: spend cache, launch cap, minimum brief, denial escalation


class SpendCache(unittest.TestCase):
    """guard-spend-cache.json: unchanged bytes are never re-read; appends, torn lines,
    truncations and corrupt caches all land on the same spend math as the uncached scan.
    In-process on a loaded copy of the script, so byte-level behavior can be watched."""

    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.session = Session(Path(self.temp.name))
        self.guard = load_guard()
        self.cache = self.session.main.with_suffix("") / "guard-spend-cache.json"
        self.prices = self.guard.load_prices(self.guard.PRICES_PATH)

    def tearDown(self) -> None:
        self.temp.cleanup()

    def spend(self) -> tuple[float, int]:
        paths = sorted(self.session.subagents.glob("*.jsonl"))
        result = self.guard.spend_usd(paths, self.guard.EPOCH, self.prices, self.cache)
        return float(result.dollars), int(result.messages)

    def haiku_out_dollars(self, output_tokens: int) -> float:
        rates = self.prices.models[self.prices.aliases.get("haiku", "haiku")]
        return output_tokens * rates["out"] / MILLION

    def test_second_call_rereads_nothing(self) -> None:
        self.session.write_agent("a1", [assistant("x", 0, 0, "claude-haiku-5-5", MILLION)])
        first_dollars, first_messages = self.spend()
        self.assertAlmostEqual(first_dollars, self.haiku_out_dollars(MILLION), places=6)
        scans: list[int] = []
        real_scan = self.guard.scan_bytes

        def counting_scan(path: Path, start: int) -> object:
            scans.append(start)
            return real_scan(path, start)

        setattr(self.guard, "scan_bytes", counting_scan)  # noqa: B010 -- a ModuleType
        # attribute; plain assignment fails the type check
        again_dollars, again_messages = self.spend()
        self.assertEqual(scans, [])  # unchanged file: not one byte is read again
        self.assertEqual((again_dollars, again_messages), (first_dollars, first_messages))

    def test_appended_bytes_flow_into_spend(self) -> None:
        self.session.write_agent("a1", [assistant("x", 0, 0, "claude-haiku-5-5", MILLION)])
        self.spend()
        self.session.append_agent("a1", [assistant("y", 1, 0, "claude-haiku-5-5", 2 * MILLION)])
        dollars, messages = self.spend()
        self.assertAlmostEqual(dollars, self.haiku_out_dollars(3 * MILLION), places=6)
        self.assertEqual(messages, 2)

    def test_half_written_tail_line_is_re_read_once_complete(self) -> None:
        self.session.write_agent("a1", [assistant("x", 0, 0, "claude-haiku-5-5", MILLION)])
        self.spend()
        raw = json.dumps(assistant("half", 1, 0, "claude-haiku-5-5", 2 * MILLION)).encode()
        path = self.session.append_agent("a1", [])
        with path.open("ab") as handle:
            handle.write(raw[: len(raw) // 2])  # torn mid-record: no closing half, no newline
        torn_dollars, _ = self.spend()
        self.assertAlmostEqual(torn_dollars, self.haiku_out_dollars(MILLION), places=6)
        with path.open("ab") as handle:
            handle.write(raw[len(raw) // 2 :] + b"\n")
        healed_dollars, healed_messages = self.spend()
        self.assertAlmostEqual(healed_dollars, self.haiku_out_dollars(3 * MILLION), places=6)
        self.assertEqual(healed_messages, 2)

    def test_truncation_and_inode_swap_rescan_from_zero(self) -> None:
        agent = self.session.write_agent("a1", [assistant("x", 0, 0, "claude-haiku-5-5", MILLION)])
        self.spend()
        agent.write_bytes(b"")  # shrunk below the cached offset: full rescan, zero spend
        truncated_dollars, _ = self.spend()
        self.assertAlmostEqual(truncated_dollars, 0.0, places=6)
        agent.unlink()
        self.session.write_agent("a1", [assistant("z", 0, 0, "claude-haiku-5-5", 2 * MILLION)])
        swapped_dollars, _ = self.spend()
        self.assertAlmostEqual(swapped_dollars, self.haiku_out_dollars(2 * MILLION), places=6)

    def test_corrupt_cache_recovers_and_rewrites(self) -> None:
        self.session.write_agent("a1", [assistant("x", 0, 0, "claude-haiku-5-5", MILLION)])
        self.spend()
        self.cache.write_bytes(b"{not json at all")
        dollars, _ = self.spend()
        self.assertAlmostEqual(dollars, self.haiku_out_dollars(MILLION), places=6)
        saved = json.loads(self.cache.read_text())  # the good state is written back
        self.assertEqual(saved["version"], 1)
        self.cache.write_text(json.dumps({"version": 99, "files": {}}))
        wrong_version_dollars, _ = self.spend()
        self.assertAlmostEqual(wrong_version_dollars, self.haiku_out_dollars(MILLION), places=6)


class LaunchCapGate(LaunchHolds):
    """The active-launch cap: 4 by default, raisable by a typed line, freed by replies."""

    def test_fifth_launch_refused_until_cap_raises_or_holds_reply(self) -> None:
        self.session.write_main([typed("budget $20")])
        self.write_holds([(1, 0.0)] * 4)
        stderr = self.assert_refused("agent", self.hook("haiku"), "reached launch cap (4)")
        self.assertIn("'launch cap <N>'", stderr)
        # a typed line raises the cap (these holds hold $0.00, so only the cap binds)
        self.session.write_main([typed("budget $20"), typed("launch cap 6")])
        self.assert_allowed("agent", self.hook("haiku"))  # now 5 are waiting
        # back at 4 the 5 holds refuse...
        self.session.write_main([typed("budget $20"), typed("launch cap 4")])
        self.assert_refused("agent", self.hook("haiku"), "reached launch cap (4)")
        # ...and replies answer the two oldest holds, freeing exactly two slots
        self.reply("a1")
        self.assert_refused("agent", self.hook("haiku"), "reached launch cap (4)")
        self.reply("a2")
        stdout = self.assert_allowed("agent", self.hook("haiku"))
        # the surviving holds are the two floors this test's allowed launches wrote
        self.assertIn("$0.01 held", stdout)


class BriefGate(GuardCase):
    """The minimum-brief check: a scoped reply shape or the bypass token, or a refusal."""

    def test_bad_brief_refused_until_scoped_or_bypassed(self) -> None:
        self.session.write_main([typed("budget $5")])
        self.assert_refused(
            "agent",
            self.hook("haiku", prompt="Go research X"),
            "brief missing scope or output bound",
        )
        stdout = self.assert_allowed("agent", self.hook("haiku", prompt=self.good_brief))
        self.assertIn("model haiku", stdout)
        self.clear_holds()
        bypass = self.assert_allowed(
            "agent", self.hook("haiku", prompt="just do it, no brief GUARD_BYPASS_BRIEF=1")
        )
        self.assertIn("model haiku", bypass)

    def test_brief_length_boundary_exactly_40(self) -> None:
        self.session.write_main([typed("budget $5")])
        # a bound keyword alone is not enough: under 40 chars is still refused
        short = "x" * 25 + " return output"
        assert len(short) == 39
        self.assert_refused("agent", self.hook("haiku", prompt=short), "output bound")
        exact = "x" * 26 + " return output"
        assert len(exact) == 40
        self.assert_allowed("agent", self.hook("haiku", prompt=exact))
        self.clear_holds()  # the allowed launch holds a floor for the next test run

    def test_explore_launch_skips_the_brief_when_nothing_is_waiting(self) -> None:
        self.session.write_main([typed("budget $5"), assistant("m0", 10)])
        hook_input: Record = {
            "transcript_path": str(self.session.main),
            "tool_input": {"description": "d", "prompt": "p", "subagent_type": "Explore"},
        }
        stdout = self.assert_allowed("agent", hook_input)
        self.assertIn("claude-opus-5-5", stdout)  # no model named: main's opener prices it


class DenialEscalation(TurnGuard):
    """The third consecutive refusal of one check names the override; an allow resets it."""

    def test_third_turn_refusal_escalates_then_resets(self) -> None:
        self.session.write_main([typed("go"), assistant("a", 11 * MILLION)])
        self.assert_refused("turn", self.hook(), "turn cap: 11.0M")
        self.assert_refused("turn", self.hook(), "turn cap: 11.0M")
        third = self.assert_refused("turn", self.hook(), "3rd consecutive denial")
        self.assertIn("'turn cap off'", third)
        # a passing turn resets the counter, so the next refusal is plain again
        self.session.write_main([typed("go"), assistant("a", MILLION)])
        self.assert_allowed("turn", self.hook())
        self.session.write_main([typed("go"), assistant("a", 11 * MILLION)])
        self.assert_refused("turn", self.hook(), "turn cap: 11.0M")


# -- mutants: exact strings in guard.py; a replacement that matches nothing fails the run

MUTANTS: dict[str, tuple[str, str]] = {
    "dedup-max": (
        "seen.output_tokens = max(seen.output_tokens, usage.output_tokens)",
        "seen.output_tokens = seen.output_tokens",
    ),
    "budget-cmp": (
        "if spend.dollars + held + floor > budget.dollars:",
        "if spend.dollars + held + floor < budget.dollars:",
    ),
    "hold-held": (
        "if spend.dollars + held + floor > budget.dollars:",
        "if spend.dollars + floor > budget.dollars:",
    ),
    "hold-write": ("kept = [*waiting, Hold(now, floor)]", "kept = [*waiting]"),
    "hold-lapse": ("if (now - hold.at).total_seconds() < HOLD_SECONDS_MAX", "if True"),
    "hold-oldest": ("if waiting and waiting[0].at <= reply:", "if waiting:"),
    "hold-release": ("if waiting and waiting[0].at <= reply:", "if False:"),
    "hold-since": ("for hold in waiting if hold.at >= budget.since)", "for hold in waiting)"),
    "hold-rhino": (
        'if first is not None and path.parent.name == "subagents":',
        "if first is not None:",
    ),
    "hold-max": ("if len(waiting) >= HOLDS_MAX:", "if len(waiting) > HOLDS_MAX:"),
    "hold-lock": ("fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)", "pass"),
    "hold-cut-line": ("continue  # a hook killed mid-write", "raise ValueError('cut')"),
    "default-cap": (
        "budget = Budget(DEFAULT_BUDGET_DOLLARS, False, EPOCH, default=True)",
        'return "guard: no budget line"',
    ),
    "human-only": ('if field(record, "origin", "kind") != "human":', "if False:"),
    "first-line": (
        'return text.split("\\n", 1)[0].strip()',
        'return text.strip().split("\\n")[-1].strip()',
    ),
    "turn-cmp": ("if tokens > cap:", "if tokens < cap:"),
    "subagent-skip": (
        'if hook_input.get("agent_id") is not None:\n        return ""',
        'if False:\n        return ""',
    ),
    "proposal-max": ("if not 0 < dollars <= PROPOSAL_DOLLARS_MAX:", "if not 0 < dollars:"),
    "proposal-zero": (
        "if not 0 < dollars <= PROPOSAL_DOLLARS_MAX:",
        "if not 0 <= dollars <= PROPOSAL_DOLLARS_MAX:",
    ),
    "proposal-nearest": ("pending = None  # only the nearest agent text", "pass  #"),
    "proposal-pair": ("pending = None  # a typed message between", "pass  #"),
    "approval-veto": ("    if VETO_PATTERN.search(reply):\n        return False\n", ""),
    "approval-one-line": (
        'if "\\n" in reply or len(reply) > APPROVAL_CHARS_MAX:',
        "if len(reply) > APPROVAL_CHARS_MAX:",
    ),
    "proposal-last-line": (
        "PROPOSAL_PATTERN.fullmatch(lines[-1])",
        "PROPOSAL_PATTERN.fullmatch(lines[0])",
    ),
    "proposal-since-oldest": (
        "newest, oldest = approvals[0], approvals[-1]",
        "newest, oldest = approvals[0], approvals[0]",
    ),
    "approval-cap": (
        "min(sum(approval.dollars for approval in approvals), PROPOSAL_DOLLARS_MAX)",
        "sum(approval.dollars for approval in approvals)",
    ),
    "approval-sum": (
        "min(sum(approval.dollars for approval in approvals), PROPOSAL_DOLLARS_MAX)",
        "min(approvals[0].dollars, PROPOSAL_DOLLARS_MAX)",
    ),
    "typed-wins": (
        "        return dataclasses.replace(typed_budget, ignored=len(approvals))\n",
        "        return dataclasses.replace(typed_budget, ignored=0) if not approvals else None\n",
    ),
    "ignored-silent": ("    if budget.ignored:", "    if False:"),
    "turn-crash-open": (
        'if mode == "turn":  # a broken turn cap',
        "if False:  # a broken turn cap",
    ),
    "cache-uptodate": ("if entry.offset >= stat.st_size:", "if entry.offset > stat.st_size:"),
    "brief-min": ("BRIEF_CHARS_MIN = 40", "BRIEF_CHARS_MIN = 4"),
    "cap-boundary": ("if len(waiting) < launch_cap:", "if len(waiting) <= launch_cap:"),
    "denial-3rd": ("DENIALS_ESCALATE_AFTER = 3", "DENIALS_ESCALATE_AFTER = 30"),
    "flat-rate-mark": ('mark not in ("", "0")', 'mark != ""'),
    "flat-rate-mode": ('hook_input.get("permission_mode") == "bypassPermissions"', "True"),
    "flat-rate-turn": (
        "    if flat_rate_paused(hook_input):\n        "
        + 'return ""  # flat-rate: no turn cap while both conditions hold\n',
        "",
    ),
    "flat-rate-note": (
        '        return f"guard: flat-rate pause active (ceiling still enforced); model {model}"',
        '        return ""',
    ),
    "exit-wrap": ("", ""),  # applied to the hook command inside HookCommands
}


def run_mutants() -> int:
    source = (SCRIPTS / "guard.py").read_text()
    survivors: list[str] = []
    for name, (original, replacement) in MUTANTS.items():
        if original and source.count(original) != 1:
            print(f"mutant {name}: original string found {source.count(original)} times")
            return 1
        with tempfile.TemporaryDirectory() as directory:
            copy = Path(directory) / "guard.py"
            copy.write_text(source.replace(original, replacement) if original else source)
            (copy.parent / "prices.json").write_bytes((SCRIPTS / "prices.json").read_bytes())
            env = {**os.environ, "GUARD_PATH": str(copy), "GUARD_MUTANT": name}
            result = subprocess.run(
                [sys.executable, "-I", __file__],
                env=env,
                capture_output=True,
                timeout=600,
                check=False,
            )
            killed = result.returncode != 0
            print(f"mutant {name}: {'killed' if killed else 'SURVIVED'}")
            if not killed:
                survivors.append(name)
    print(f"mutants: {len(MUTANTS) - len(survivors)}/{len(MUTANTS)} killed")
    return 1 if survivors else 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--mutants"]:
        sys.exit(run_mutants())
    unittest.main()
