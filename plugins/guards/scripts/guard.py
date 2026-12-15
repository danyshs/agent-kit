#!/usr/bin/env python3
"""PreToolUse guards for Claude Code.

guard.py agent  -> on Agent calls: model ceiling, a minimum brief, the parallel launch
                   cap, then the user's budget (typed, or a proposal the user approved,
                   else a $10 default). Each allowed launch holds its floor in
                   <session>/guard-launches.jsonl until its sub-agent replies, so
                   launches in one message can't all pass on the same spend. Sub-agent
                   transcripts are counted through <session>/guard-spend-cache.json,
                   which remembers per-file byte offsets so unchanged bytes are never
                   re-read or re-parsed on the next launch.
guard.py turn   -> on every main-agent call: the turn cap (10M tokens by default; the
                   GUARD_TURN_CAP settings env replaces that default with "20M" or lifts
                   it with "off").

A refusal is counted in <session>/guard-denials.json per check; the third consecutive
refusal of the same check says so and names the override. Any check that passes resets
its counter. A corrupted state file resets to empty rather than masking the refusal.

Exit 0 allows, exit 2 refuses with one stderr line. The hooks.json wrapper turns any
other status into 2. A crash refuses an Agent launch but lets other tool calls through.
Standard library only; runs on python 3.9.
"""

from __future__ import annotations

import contextlib
import dataclasses
import datetime
import fcntl
import json
import os
import re
import sys
import time
from collections.abc import Generator, Iterator
from dataclasses import dataclass
from pathlib import Path
from typing import BinaryIO, cast

MEGABYTE = 1024 * 1024
MAIN_BYTES_MAX = 512 * MEGABYTE  # a review session hit 262 MB mid-review; 128 refused it
SUBAGENT_FILES_MAX = 64  # most seen in one session 15
SUBAGENT_BYTES_MAX = 64 * MEGABYTE  # most seen in one session 13.4 MB
STDIN_BYTES_MAX = 16 * MEGABYTE  # a launch prompt is the big part
BLOCK_BYTES = MEGABYTE
TOKENS_PER_MILLION = 1_000_000
TURN_CAP_DEFAULT = 10 * TOKENS_PER_MILLION
TURN_CAP_MILLIONS_MAX = 100
RATE_NAMES = ("in", "cw5m", "cw1h", "cr", "out")
PRICES_PATH = Path(__file__).resolve().with_name("prices.json")
AGENT_ID_PATTERN = re.compile(r"[A-Za-z0-9_-]{1,64}")
BUDGET_PATTERN = re.compile(r"budget\s+(\$?\d+(\.\d{1,2})?|off)", re.IGNORECASE)
PROPOSAL_PATTERN = re.compile(r"proposed\s+budget\s+\$(\d+(\.\d{1,2})?)", re.IGNORECASE)
APPROVAL_PATTERN = re.compile(
    r"\b(yes|ok|okay|sure|approve|approved|go|go on|go ahead|continue|proceed|do it|keep going"
    r"|sounds good|lgtm)\b",
    re.IGNORECASE,
)
# any of these and it is not a plain yes: a doubt, a condition, or a number of the user's own
VETO_PATTERN = re.compile(
    r"\?|\$|\b(no|not|don't|dont|wait|but|stop|hold|cancel|instead)\b", re.IGNORECASE
)
APPROVAL_CHARS_MAX = 120  # real approvals are a few words
PROPOSAL_DOLLARS_MAX = 20.0  # over this the user types the line; a "yes" is too cheap for it
DEFAULT_BUDGET_DOLLARS = 10.0  # no line and no approval still stops a runaway fan-out
LEDGER_NAME = "guard-launches.jsonl"
CACHE_NAME = "guard-spend-cache.json"
CACHE_VERSION = 1
DENIALS_NAME = "guard-denials.json"
DENIAL_KEYS = ("agent:brief", "agent:launch_cap", "agent:budget", "turn:cap")
DENIALS_ESCALATE_AFTER = 3  # the third consecutive refusal of one check names the override
BRIEF_CHARS_MIN = 40
BRIEF_BOUND_PATTERN = re.compile(
    r"\b(return|output|format|limit|max|rounds?|words?|lines?|scope|files?)\b", re.IGNORECASE
)
BRIEF_BYPASS_TOKEN = "GUARD_BYPASS_BRIEF=1"  # typed in the launch prompt to skip the brief check
LAUNCH_CAP_DEFAULT = 4
LAUNCH_CAP_PATTERN = re.compile(r"launch\s+cap\s+(\d{1,2}|off)", re.IGNORECASE)
HOLD_SECONDS_MAX = 600  # a hold no reply has answered by then was a launch that never ran
HOLDS_MAX = 64  # more launches than this in HOLD_SECONDS_MAX is a loop, not a fan-out
LOCK_TRIES_MAX = 100
LOCK_POLL_SECONDS = 0.02  # 100 tries: 2 s of the hook's 10 s timeout
EPOCH = datetime.datetime(1970, 1, 1, tzinfo=datetime.timezone.utc)
TURN_CAP_PATTERN = re.compile(r"turn\s+cap\s+(\d{1,3}m|off)", re.IGNORECASE)
SYNTHETIC_MODEL = "<synthetic>"
FLAT_RATE_MARK = "GUARD_FLAT_RATE_MARK"  # launcher-set; a flat-subscription session marker
TURN_CAP_ENV = "GUARD_TURN_CAP"  # settings env: "20m" replaces the 10M default, "off" lifts it

Record = dict[str, object]


class Refusal(Exception):
    """A decision to refuse; the message is the whole stderr line after 'guard: '."""


# -- decoding: transcript lines are untrusted JSON, narrowed here and nowhere else


def as_object(value: object) -> dict[str, object] | None:
    """A JSON object with str keys, else None. The one place a dict's types are pinned."""
    if not isinstance(value, dict):
        return None
    # isinstance proved a dict; JSON keys are already strings, str() only pins the type
    untyped = cast("dict[object, object]", value)
    return {str(key): item for key, item in untyped.items()}


def as_list(value: object) -> list[object] | None:
    """A JSON array, else None; its items stay unchecked objects."""
    if not isinstance(value, list):
        return None
    return cast("list[object]", value)  # isinstance proved a list; object hides nothing


def field(value: object, *keys: str) -> object:
    for key in keys:
        record = as_object(value)
        if record is None:
            return None
        value = record.get(key)
    return value


def text_of(content: object) -> str | None:
    """String content, or the first text block of list content (images ride along)."""
    if isinstance(content, str):
        return content
    blocks = as_list(content)
    if blocks is not None:
        for block in blocks:
            if field(block, "type") == "text":
                text = field(block, "text")
                if isinstance(text, str):
                    return text
    return None


def typed_text(record: Record) -> str | None:
    """The text of a message the user typed, else None."""
    if record.get("type") == "user":
        if field(record, "origin", "kind") != "human":
            return None
        if record.get("isMeta"):
            return None
        return text_of(field(record, "message", "content"))
    if record.get("type") == "attachment":
        if field(record, "attachment", "type") != "queued_command":
            return None
        if field(record, "attachment", "origin", "kind") != "human":
            return None
        return text_of(field(record, "attachment", "prompt"))
    return None


def first_line(text: str) -> str:
    return text.split("\n", 1)[0].strip()


def parse_line(raw: bytes, is_last: bool) -> Record | None:
    """A half-written last line is skipped; a broken line anywhere else is an error."""
    try:
        value: object = json.loads(raw)
    except ValueError:
        if is_last:
            return None
        raise
    return as_object(value)


def timestamp_of(record: Record) -> datetime.datetime:
    stamp = record.get("timestamp")
    if not isinstance(stamp, str):
        raise TypeError("transcript line without a timestamp")
    # hooks run /usr/bin/python3 (3.9), whose fromisoformat rejects a trailing Z
    zoned = stamp[:-1] + "+00:00" if stamp.endswith("Z") else stamp
    parsed = datetime.datetime.fromisoformat(zoned)
    if parsed.tzinfo is None:
        raise ValueError(f"timestamp without a zone: {stamp}")
    return parsed


# -- usage: one message is written on several lines with one id; keep the largest per field


@dataclass
class Usage:
    model: str
    input_tokens: int
    cache_write_5m_tokens: int
    cache_write_1h_tokens: int
    cache_read_tokens: int
    output_tokens: int

    def total_tokens(self) -> int:
        return (
            self.input_tokens
            + self.cache_write_5m_tokens
            + self.cache_write_1h_tokens
            + self.cache_read_tokens
            + self.output_tokens
        )


def count(value: object) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        return 0
    if value < 0:
        raise ValueError(f"negative token count {value}")  # transcript data, not an invariant
    return value


def usage_of(record: Record) -> Usage | None:
    if record.get("type") != "assistant":
        return None
    model = field(record, "message", "model")
    usage = as_object(field(record, "message", "usage"))
    if not isinstance(model, str) or model == SYNTHETIC_MODEL or usage is None:
        return None
    # mid-stream lines can carry the TTL breakdown with a total of 0 (10 seen); trust the
    # breakdown, and count any excess in the total as 5-minute writes
    write_total = count(field(usage, "cache_creation_input_tokens"))
    write_1h = count(field(usage, "cache_creation", "ephemeral_1h_input_tokens"))
    write_5m = count(field(usage, "cache_creation", "ephemeral_5m_input_tokens"))
    return Usage(
        model=model,
        input_tokens=count(field(usage, "input_tokens")),
        cache_write_5m_tokens=max(write_5m, write_total - write_1h),
        cache_write_1h_tokens=write_1h,
        cache_read_tokens=count(field(usage, "cache_read_input_tokens")),
        output_tokens=count(field(usage, "output_tokens")),
    )


def dedup_usage(records: list[Record]) -> dict[str, Usage]:
    by_id: dict[str, Usage] = {}
    for record in records:
        usage = usage_of(record)
        message_id = field(record, "message", "id")
        if usage is None or not isinstance(message_id, str):
            continue
        seen = by_id.get(message_id)
        if seen is None:
            by_id[message_id] = usage
            continue
        seen.input_tokens = max(seen.input_tokens, usage.input_tokens)
        seen.cache_write_5m_tokens = max(seen.cache_write_5m_tokens, usage.cache_write_5m_tokens)
        seen.cache_write_1h_tokens = max(seen.cache_write_1h_tokens, usage.cache_write_1h_tokens)
        seen.cache_read_tokens = max(seen.cache_read_tokens, usage.cache_read_tokens)
        seen.output_tokens = max(seen.output_tokens, usage.output_tokens)
    return by_id


# -- reading: backwards in 1 MB blocks, so the common case reads only the current turn


def lines_reversed(path: Path, size_bytes: int) -> Iterator[bytes]:
    assert 0 <= size_bytes <= MAIN_BYTES_MAX, size_bytes
    with path.open("rb") as handle:
        position = size_bytes
        carry = b""
        blocks_max = size_bytes // BLOCK_BYTES + 1
        for _ in range(blocks_max):
            if position == 0:
                break
            read_bytes = min(BLOCK_BYTES, position)
            position -= read_bytes
            handle.seek(position)
            # \n never occurs inside a UTF-8 sequence, so a byte split cannot cut a character
            parts = (handle.read(read_bytes) + carry).split(b"\n")
            carry = parts[0]
            for part in reversed(parts[1:]):
                if part:
                    yield part
        assert position == 0, position
        if carry:
            yield carry


def checked_size(path: Path, limit_bytes: int) -> int:
    if not path.is_file():
        raise Refusal(f"refused: transcript missing: {path}; fix: restart the session")
    size_bytes = path.stat().st_size
    if size_bytes > limit_bytes:
        raise Refusal(
            f"refused: {path} is {size_bytes // MEGABYTE} MB, over the"
            f" {limit_bytes // MEGABYTE} MB limit; fix: /clear, or raise the limit in guard.py"
        )
    return size_bytes


def main_transcript(hook_input: Record) -> Path:
    value = hook_input.get("transcript_path")
    if not isinstance(value, str) or not value:
        raise Refusal("refused: hook input has no transcript_path; fix: check the hook setup")
    path = Path(value)
    # nested launches still get the main transcript (probed); a change must show, not miscount
    if path.parent.name == "subagents":
        raise Refusal(f"refused: transcript_path is a sub-agent's: {path}; fix: update guard.py")
    return path


def flat_rate_paused(hook_input: Record) -> bool:
    """A launcher session on a flat-subscription model side: the launcher sets the marker env
    and keeps the session in bypass mode, the subscription side. Switching to a metered model
    flips the mode and the caps return. Fails closed: only a non-empty marker other than "0"
    AND exactly bypass mode pause anything; transcript text can never set either. The ceiling
    check runs before this, so it applies even while paused."""
    mark = os.environ.get(FLAT_RATE_MARK, "")
    return mark not in ("", "0") and hook_input.get("permission_mode") == "bypassPermissions"


# -- turn mode


def turn_cap_of(line: str) -> str | None:
    """'off', a cap in tokens as digits, or None when the line is not a valid cap line."""
    match = TURN_CAP_PATTERN.fullmatch(line)
    if match is None:
        return None
    value = match.group(1).lower()
    if value == "off":
        return value
    millions = int(value[:-1])
    if millions < 1 or millions > TURN_CAP_MILLIONS_MAX:
        return None
    return str(millions * TOKENS_PER_MILLION)


def read_back(path: Path, size_bytes: int) -> list[Record]:
    """The current turn's records, plus the latest earlier typed numeric cap line, in file order."""
    kept: list[Record] = []
    turn_started = False
    for index, raw in enumerate(lines_reversed(path, size_bytes)):
        human = b'"human"' in raw
        if not human and (turn_started or b'"assistant"' not in raw):
            continue
        record = parse_line(raw, index == 0)
        if record is None:
            continue
        text = typed_text(record) if human else None
        cap = None if text is None else turn_cap_of(first_line(text))
        if turn_started:
            if cap is not None and cap != "off":
                kept.append(record)
                break
            continue
        kept.append(record)
        if text is not None:
            turn_started = True
            if cap is not None:
                break  # the turn start sets its own cap; nothing earlier matters
    kept.reverse()
    return kept


def turn_cap(records: list[Record]) -> int | None:
    """Tokens allowed this turn; None = off. Off applies only to the turn it starts."""
    lines = [first_line(text) for text in map(typed_text, records) if text is not None]
    if lines and turn_cap_of(lines[-1]) == "off":
        return None
    for line in reversed(lines):
        cap = turn_cap_of(line)
        if cap is not None and cap != "off":
            return int(cap)
    return turn_cap_default()


def turn_cap_default() -> int | None:
    """The cap when no typed line named one: the GUARD_TURN_CAP settings env, else 10M.
    Only the environment can set the override (transcript text cannot), a typed line beats
    it, and a bad value falls back to the hard default rather than lifting the guard."""
    raw = os.environ.get(TURN_CAP_ENV, "").strip()
    value = turn_cap_of(f"turn cap {raw}") if raw else None  # reuse the typed-line validation
    if value == "off":
        return None
    return int(value) if value is not None else TURN_CAP_DEFAULT


def turn_tokens(records: list[Record]) -> int:
    start = 0
    for index, record in enumerate(records):
        if typed_text(record) is not None:
            start = index + 1
    tokens = sum(usage.total_tokens() for usage in dedup_usage(records[start:]).values())
    assert tokens >= 0, tokens
    return tokens


def run_turn(hook_input: Record) -> str:
    if hook_input.get("agent_id") is not None:
        return ""  # sub-agent calls are agent mode's, by budget
    if flat_rate_paused(hook_input):
        return ""  # flat-rate: no turn cap while both conditions hold
    path = main_transcript(hook_input)
    records = read_back(path, checked_size(path, MAIN_BYTES_MAX))
    cap = turn_cap(records)
    if cap is None:
        denial_clear(path, "turn:cap")
        return ""
    tokens = turn_tokens(records)
    if tokens <= cap:
        denial_clear(path, "turn:cap")
        return ""
    refusals = denial_bump(path, "turn:cap")
    if refusals >= DENIALS_ESCALATE_AFTER:
        raise Refusal(
            f"turn cap (3rd consecutive denial): {tokens / TOKENS_PER_MILLION:.1f}M of"
            f" {cap // TOKENS_PER_MILLION}M tokens this turn; fix: stop calling tools; user"
            " replies to start a new turn or types 'turn cap off'"
        )
    raise Refusal(
        f"turn cap: {tokens / TOKENS_PER_MILLION:.1f}M of {cap // TOKENS_PER_MILLION}M"
        f" tokens this turn; fix: user replies, or types 'turn cap <bigger>M'"
    )


# -- prices


@dataclass(frozen=True)
class Prices:
    ceiling: str
    floor_tokens: int
    aliases: dict[str, str]
    families: dict[str, str]
    models: dict[str, dict[str, float]]


def string_map(value: object, name: str) -> dict[str, str]:
    entries = as_object(value)
    if entries is None:
        raise TypeError(f"{name} is not an object")
    result: dict[str, str] = {}
    for key, item in entries.items():
        if not isinstance(item, str):
            raise TypeError(f"{name} holds a non-string entry")
        result[key] = item
    return result


def rate_table(value: object) -> dict[str, dict[str, float]]:
    table = as_object(value)
    if table is None or not table:
        raise ValueError("models is not a non-empty object")
    models: dict[str, dict[str, float]] = {}
    for model_id, rates in table.items():
        row: dict[str, float] = {}
        for name in RATE_NAMES:
            rate = field(rates, name)
            if isinstance(rate, bool) or not isinstance(rate, (int, float)) or rate < 0:
                raise ValueError(f"models.{model_id}.{name} is not a rate")
            row[name] = float(rate)
        models[model_id] = row
    return models


def load_prices(path: Path) -> Prices:
    try:
        data: object = json.loads(path.read_text(encoding="utf-8"))
        prices = Prices(
            ceiling=str(field(data, "ceiling")),
            floor_tokens=count(field(data, "floor_tokens")),
            aliases=string_map(field(data, "aliases"), "aliases"),
            families=string_map(field(data, "families"), "families"),
            models=rate_table(field(data, "models")),
        )
        targets = [prices.ceiling, *prices.aliases.values(), *prices.families.values()]
        for target in targets:
            if target not in prices.models:
                raise ValueError(f"{target} has no rates")
        if prices.floor_tokens == 0:
            raise ValueError("floor_tokens is missing or zero")
    except (OSError, ValueError, TypeError) as error:
        raise Refusal(f"refused: {path} unreadable: {error}; fix: correct {path}") from error
    return prices


@dataclass(frozen=True)
class LaunchRates:
    rates: dict[str, float]
    priced: bool  # False: a newer id than the table, priced by its family


def rates_for_launch(model: str, prices: Prices) -> LaunchRates:
    model_id = prices.aliases.get(model, model)
    if model_id in prices.models:
        return LaunchRates(prices.models[model_id], True)
    for prefix, family_id in prices.families.items():
        if model_id.startswith(prefix):
            return LaunchRates(prices.models[family_id], False)
    raise Refusal(f"refused: unknown model {model}; fix: add it to {PRICES_PATH}")


def check_ceiling(model: str, rates: dict[str, float], prices: Prices) -> None:
    ceiling = prices.models[prices.ceiling]
    for name in RATE_NAMES:
        if rates[name] > ceiling[name]:
            raise Refusal(
                f"refused: model {model} is above the ceiling {prices.ceiling}"
                f" ({name} {rates[name]} > {ceiling[name]} $/M); fix: name a model at or"
                f" below Opus in the launch"
            )


def floor_usd(rates: dict[str, float], prices: Prices) -> float:
    return prices.floor_tokens * rates["cw5m"] / TOKENS_PER_MILLION


# -- agent mode


def latest_model(path: Path, limit_bytes: int) -> str:
    for index, raw in enumerate(lines_reversed(path, checked_size(path, limit_bytes))):
        if b'"assistant"' not in raw:
            continue
        record = parse_line(raw, index == 0)
        usage = None if record is None else usage_of(record)
        if usage is not None:
            return usage.model
    raise Refusal(f"refused: no model found in {path}; fix: name a model in the launch")


def resolve_model(hook_input: Record, main_path: Path) -> str:
    named = field(hook_input, "tool_input", "model")
    if isinstance(named, str) and named:
        return named
    # a launch that names no model runs the launcher's
    agent_id = hook_input.get("agent_id")
    if agent_id is None:
        return latest_model(main_path, MAIN_BYTES_MAX)
    if not isinstance(agent_id, str) or AGENT_ID_PATTERN.fullmatch(agent_id) is None:
        raise Refusal(f"refused: odd agent_id {agent_id!r}; fix: name a model in the launch")
    launcher = main_path.with_suffix("") / "subagents" / f"agent-{agent_id}.jsonl"
    return latest_model(launcher, SUBAGENT_BYTES_MAX)


@dataclass(frozen=True)
class Budget:
    dollars: float | None  # None with off=False: no budget line at all
    off: bool
    since: datetime.datetime | None
    approved: bool = False  # from approved proposals, not a typed line
    ignored: int = 0  # approved proposals newer than the typed line, which don't count
    default: bool = False  # DEFAULT_BUDGET_DOLLARS: no line and no approved proposal


def proposal_dollars(text: str) -> float | None:
    """N from a reply whose last non-empty line is `proposed budget $N`, if 0 < N <= max."""
    lines = [line.strip().strip("`*").strip() for line in text.split("\n")]
    lines = [line for line in lines if line]
    if not lines:
        return None
    match = PROPOSAL_PATTERN.fullmatch(lines[-1])
    if match is None:
        return None
    dollars = float(match.group(1))
    if not 0 < dollars <= PROPOSAL_DOLLARS_MAX:
        return None
    assert dollars == round(dollars, 2), dollars  # the pattern allows two decimals at most
    return dollars


def assistant_text(record: Record) -> str | None:
    """All text blocks of an agent line joined, else None (tool calls and thinking only)."""
    if record.get("type") != "assistant":
        return None
    content = as_list(field(record, "message", "content"))
    if content is None:
        return None
    texts = [field(block, "text") for block in content if field(block, "type") == "text"]
    return "\n".join(text for text in texts if isinstance(text, str)) or None


def is_approval(text: str) -> bool:
    """A one-line reply with an approval word and nothing that doubts or conditions it."""
    reply = text.strip()
    if "\n" in reply or len(reply) > APPROVAL_CHARS_MAX:
        return False
    if VETO_PATTERN.search(reply):
        return False
    return APPROVAL_PATTERN.search(reply) is not None


@dataclass(frozen=True)
class Approval:
    dollars: float
    since: datetime.datetime


def scan_budget(main_path: Path, size_bytes: int) -> tuple[Budget | None, list[Approval]]:
    """Newest typed budget line (stops the scan), plus approvals newer than it, newest first."""
    approvals: list[Approval] = []
    pending: Record | None = None  # a typed approval word waiting for the agent text before it
    for index, raw in enumerate(lines_reversed(main_path, size_bytes)):
        if pending is not None and b'"assistant"' in raw:
            reply = parse_line(raw, index == 0)
            spoken = None if reply is None else assistant_text(reply)
            if spoken is not None:
                dollars = proposal_dollars(spoken)
                if dollars is not None:
                    assert typed_text(pending) is not None, pending
                    approvals.append(Approval(dollars, timestamp_of(pending)))
                pending = None  # only the nearest agent text can pair with it
        if b'"human"' not in raw:
            continue
        record = parse_line(raw, index == 0)
        text = None if record is None else typed_text(record)
        if record is None or text is None:
            continue
        pending = None  # a typed message between an approval word and the proposal breaks the pair
        if is_approval(text):
            pending = record
            continue
        match = BUDGET_PATTERN.fullmatch(first_line(text))
        if match is None:
            continue
        value = match.group(1).lower()
        if value == "off":
            return Budget(None, True, None), approvals
        dollars = float(value.lstrip("$"))
        if dollars > 0:
            return Budget(dollars, False, timestamp_of(record)), approvals
    return None, approvals


def budget_line(main_path: Path) -> Budget:
    """A typed line beats every proposal, in any order. Without one, approved amounts add up,
    capped at PROPOSAL_DOLLARS_MAX, with spend counted from the oldest approval, so a run of
    'go' replies never lets more than the cap through in one session."""
    size_bytes = checked_size(main_path, MAIN_BYTES_MAX)
    if size_bytes == 0:
        raise Refusal(f"refused: transcript empty: {main_path}; fix: restart the session")
    typed_budget, approvals = scan_budget(main_path, size_bytes)
    if typed_budget is not None:
        return dataclasses.replace(typed_budget, ignored=len(approvals))
    if not approvals:
        return Budget(None, False, None)
    newest, oldest = approvals[0], approvals[-1]
    assert oldest.since <= newest.since, (oldest, newest)
    dollars = min(sum(approval.dollars for approval in approvals), PROPOSAL_DOLLARS_MAX)
    assert 0 < dollars <= PROPOSAL_DOLLARS_MAX, dollars
    return Budget(dollars, False, oldest.since, approved=True)


def subagent_files(main_path: Path) -> list[Path]:
    """Sub-agent transcripts, plus the headless rhino transcripts scripts/rhino.py copies in."""
    session_dir = main_path.with_suffix("")
    paths: list[Path] = []
    for name in ("subagents", "rhinos"):  # rhinos/ runs outside the Agent tool, so copied here
        directory = session_dir / name
        if directory.is_dir():
            paths.extend(sorted(directory.glob("*.jsonl")))
    if len(paths) > SUBAGENT_FILES_MAX:
        raise Refusal(
            f"refused: {len(paths)} sub-agent transcripts, over {SUBAGENT_FILES_MAX};"
            f" fix: /clear, or raise the limit in guard.py"
        )
    total_bytes = sum(path.stat().st_size for path in paths)
    if total_bytes > SUBAGENT_BYTES_MAX:
        raise Refusal(
            f"refused: sub-agent transcripts total {total_bytes // MEGABYTE} MB, over"
            f" {SUBAGENT_BYTES_MAX // MEGABYTE} MB; fix: /clear, or raise the limit in guard.py"
        )
    return paths


@dataclass(frozen=True)
class Spend:
    dollars: float
    files: int
    messages: int
    unpriced: int
    first_replies: tuple[datetime.datetime, ...] = ()  # one per sub-agent that has replied


# -- spend cache: <session>/guard-spend-cache.json remembers a byte offset per transcript,
# -- so an unchanged sub-agent file is counted from cache without reading its bytes again


def iso(stamp: datetime.datetime) -> str:
    return stamp.astimezone(datetime.timezone.utc).isoformat()


def parse_iso(value: object) -> datetime.datetime | None:
    if not isinstance(value, str):
        return None
    try:
        zoned = value[:-1] + "+00:00" if value.endswith("Z") else value
        stamp = datetime.datetime.fromisoformat(zoned)
    except ValueError:
        return None
    return stamp if stamp.tzinfo is not None else None


@dataclass
class StampUsage:
    """One assistant message's largest token row, stamped with when it was written."""

    stamp: datetime.datetime
    model: str
    input_tokens: int
    cache_write_5m_tokens: int
    cache_write_1h_tokens: int
    cache_read_tokens: int
    output_tokens: int

    def merge(self, other: StampUsage) -> None:
        """dedup_usage's max-merge, applied when a message id repeats."""
        self.input_tokens = max(self.input_tokens, other.input_tokens)
        self.cache_write_5m_tokens = max(self.cache_write_5m_tokens, other.cache_write_5m_tokens)
        self.cache_write_1h_tokens = max(self.cache_write_1h_tokens, other.cache_write_1h_tokens)
        self.cache_read_tokens = max(self.cache_read_tokens, other.cache_read_tokens)
        self.output_tokens = max(self.output_tokens, other.output_tokens)

    def to_json(self) -> dict[str, object]:
        return {
            "ts": iso(self.stamp),
            "model": self.model,
            "in": self.input_tokens,
            "cw5m": self.cache_write_5m_tokens,
            "cw1h": self.cache_write_1h_tokens,
            "cr": self.cache_read_tokens,
            "out": self.output_tokens,
        }


def usage_of_row(row: object) -> StampUsage | None:
    """A StampUsage from a cache row, or None when the row is not one this file writes."""
    record = as_object(row)
    if record is None:
        return None
    stamp = parse_iso(record.get("ts"))
    model = record.get("model")
    if stamp is None or not isinstance(model, str):
        return None
    for name in ("in", "cw5m", "cw1h", "cr", "out"):
        value = record.get(name)
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            return None
    return StampUsage(
        stamp=stamp,
        model=model,
        input_tokens=count(record.get("in")),
        cache_write_5m_tokens=count(record.get("cw5m")),
        cache_write_1h_tokens=count(record.get("cw1h")),
        cache_read_tokens=count(record.get("cr")),
        output_tokens=count(record.get("out")),
    )


@dataclass
class FileEntry:
    """The cache's row for one sub-agent transcript: where reading stopped, and the
    messages seen so far."""

    inode: int
    offset: int
    first_reply_iso: str | None
    rows: dict[str, StampUsage]

    @property
    def first_reply(self) -> datetime.datetime | None:
        return parse_iso(self.first_reply_iso)

    def to_json(self) -> dict[str, object]:
        return {
            "inode": self.inode,
            "offset": self.offset,
            "first_reply_iso": self.first_reply_iso,
            "usages": {key: row.to_json() for key, row in self.rows.items()},
        }


def cache_key(session_dir: Path, path: Path) -> str:
    """The sub-path under the session dir, like 'subagents/agent-abc.jsonl'."""
    return path.relative_to(session_dir).as_posix()


def previous_entry(cache: dict[str, object], key: str) -> FileEntry | None:
    """The cached row for one file, or None when it is absent or not a row we wrote."""
    files = as_object(cache.get("files"))
    row = None if files is None else as_object(files.get(key))
    if row is None:
        return None
    inode, offset = row.get("inode"), row.get("offset")
    for value in (inode, offset):
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            return None
    rows = as_object(row.get("usages"))
    if rows is None:
        return None
    stamped: dict[str, StampUsage] = {}
    for message_id, usage_row in rows.items():
        usage = usage_of_row(usage_row)
        if usage is None:
            return None  # one bad row indicts the whole entry: rescan, never guess
        stamped[message_id] = usage
    reply_iso = row.get("first_reply_iso")
    return FileEntry(
        inode=cast(int, inode),
        offset=cast(int, offset),
        first_reply_iso=reply_iso if isinstance(reply_iso, str) else None,
        rows=stamped,
    )


def scan_bytes(path: Path, start: int) -> tuple[list[Record], int]:
    """Assistant records from start up to the last complete line. A half-written trailing
    line stays unscanned, so the next call re-reads it. All scanned lines are complete
    by construction, so a broken one is an error, exactly as in the uncached scan."""
    size_bytes = path.stat().st_size
    if start >= size_bytes:
        return [], start
    with path.open("rb") as handle:
        handle.seek(start)
        data = handle.read(size_bytes - start)
    assert len(data) == size_bytes - start, (start, size_bytes)
    end = data.rfind(b"\n")
    if end < 0:
        return [], start
    records: list[Record] = []
    for raw in data[:end].split(b"\n"):
        if not raw:
            continue
        record = parse_line(raw, False)
        if record is not None:
            records.append(record)
    return records, start + end + 1


def cached_entry(path: Path, key: str, cache: dict[str, object]) -> FileEntry:
    """The file's entry brought up to date. A missing, corrupt, inode-swapped or
    truncated cache row rescans the file from byte zero."""
    stat = path.stat()
    assert stat.st_size >= 0, stat
    previous = previous_entry(cache, key)
    if previous is not None and previous.inode == stat.st_ino and previous.offset <= stat.st_size:
        entry: FileEntry = previous
    else:
        entry = FileEntry(stat.st_ino, 0, None, {})
    if entry.offset >= stat.st_size:
        pass  # nothing new: the cached rows are the scan, and no byte is read twice
    else:
        # the min() covers a transcript that shrank to above the old offset: rescan
        # from where the file now ends, so bad rows never survive a truncation
        start = min(entry.offset, stat.st_size)
        records, entry.offset = scan_bytes(path, start)
        assert entry.offset <= stat.st_size, (entry.offset, stat.st_size)
        first = entry.first_reply
        for record in records:
            # api-request-blob lines mention "assistant" and carry no timestamp
            if record.get("type") != "assistant":
                continue
            stamp = timestamp_of(record)
            first = stamp if first is None else min(first, stamp)
            usage = usage_of(record)
            message_id = field(record, "message", "id")
            if usage is None or not isinstance(message_id, str):
                continue
            row = StampUsage(
                stamp,
                usage.model,
                usage.input_tokens,
                usage.cache_write_5m_tokens,
                usage.cache_write_1h_tokens,
                usage.cache_read_tokens,
                usage.output_tokens,
            )
            seen = entry.rows.get(message_id)
            if seen is None:
                entry.rows[message_id] = row
            else:
                seen.merge(row)
        if first is not None:
            entry.first_reply_iso = iso(first)
        entry.inode = stat.st_ino
    files = cast("dict[str, object]", cache["files"])
    files[key] = entry.to_json()
    return entry


def load_cache(path: Path) -> dict[str, object]:
    """The whole cache; a corrupt or wrong-version file resets to empty, never masks math."""
    try:
        data: object = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {"version": CACHE_VERSION, "files": {}}
    files = as_object(field(data, "files"))
    if field(data, "version") != CACHE_VERSION or files is None:
        return {"version": CACHE_VERSION, "files": {}}
    return {"version": CACHE_VERSION, "files": files}


def save_cache(path: Path, cache: dict[str, object]) -> None:
    """In-place rewrite under the cache's own lock, the same crash story as the holds
    ledger: a torn write parses as corrupt next call and costs one full rescan."""
    files = cast("dict[str, object]", cache["files"])
    assert files is not None, cache
    with locked(path) as handle:
        handle.seek(0)
        handle.truncate()
        handle.write(
            json.dumps({"version": CACHE_VERSION, "files": files}, separators=(",", ":")).encode()
            + b"\n"
        )
        handle.flush()


def spend_usd(
    paths: list[Path], since: datetime.datetime, prices: Prices, cache_path: Path | None = None
) -> Spend:
    """Dollars spent since `since`, plus one reply stamp per sub-agent that has replied.

    A row's stamp is its message's earliest line, so a message that somehow straddles
    `since` is missed rather than double-counted; transcripts append whole messages."""
    if cache_path is None:
        return scanned_spend(paths, since, prices)
    cache = load_cache(cache_path)
    session_dir = cache_path.parent  # cache_path lives at the session dir's root
    entries = [cached_entry(path, cache_key(session_dir, path), cache) for path in paths]
    try:
        save_cache(cache_path, cache)
    except (OSError, Refusal) as error:
        print(f"guard: note: spend cache not saved ({error}); spend still counted", file=sys.stderr)
    first_replies: list[datetime.datetime] = []
    for path, entry in zip(paths, entries):
        first = entry.first_reply
        if first is not None and path.parent.name == "subagents":  # rhinos never hold
            first_replies.append(first)
    # message ids are unique per sub-agent; merge cross-file by id anyway, as the
    # uncached scan did over its joined record list
    joined: dict[str, StampUsage] = {}
    for entry in entries:
        for message_id, usage in entry.rows.items():
            seen = joined.get(message_id)
            if seen is None:
                joined[message_id] = StampUsage(
                    usage.stamp,
                    usage.model,
                    usage.input_tokens,
                    usage.cache_write_5m_tokens,
                    usage.cache_write_1h_tokens,
                    usage.cache_read_tokens,
                    usage.output_tokens,
                )
            else:
                seen.merge(usage)
    dollars = 0.0
    unpriced = 0
    messages = 0
    for usage in joined.values():
        if usage.stamp < since:
            continue
        messages += 1
        rates = prices.models.get(usage.model)
        if rates is None:
            rates = prices.models[prices.ceiling]  # unknown ids are priced high, never refused
            unpriced += 1
        dollars += (
            usage.input_tokens * rates["in"]
            + usage.cache_write_5m_tokens * rates["cw5m"]
            + usage.cache_write_1h_tokens * rates["cw1h"]
            + usage.cache_read_tokens * rates["cr"]
            + usage.output_tokens * rates["out"]
        ) / TOKENS_PER_MILLION
    assert dollars >= 0, dollars
    return Spend(dollars, len(paths), messages, unpriced, tuple(sorted(first_replies)))


def scanned_spend(paths: list[Path], since: datetime.datetime, prices: Prices) -> Spend:
    """The uncached fall-back: parse every transcript from byte zero."""
    records: list[Record] = []
    first_replies: list[datetime.datetime] = []
    for path in paths:
        raws = [raw for raw in path.read_bytes().split(b"\n") if raw]
        first: datetime.datetime | None = None
        for index, raw in enumerate(raws):
            if b'"assistant"' not in raw:
                continue
            record = parse_line(raw, index == len(raws) - 1)
            # api-request-blob lines mention "assistant" and carry no timestamp
            if record is None or record.get("type") != "assistant":
                continue
            stamp = timestamp_of(record)
            first = stamp if first is None else min(first, stamp)
            if stamp >= since:
                records.append(record)
        if first is not None and path.parent.name == "subagents":  # rhinos never hold
            first_replies.append(first)
    usages = dedup_usage(records)
    dollars = 0.0
    unpriced = 0
    for usage in usages.values():
        rates = prices.models.get(usage.model)
        if rates is None:
            rates = prices.models[prices.ceiling]  # unknown ids are priced high, never refused
            unpriced += 1
        dollars += (
            usage.input_tokens * rates["in"]
            + usage.cache_write_5m_tokens * rates["cw5m"]
            + usage.cache_write_1h_tokens * rates["cw1h"]
            + usage.cache_read_tokens * rates["cr"]
            + usage.output_tokens * rates["out"]
        ) / TOKENS_PER_MILLION
    assert dollars >= 0, dollars
    return Spend(dollars, len(paths), len(usages), unpriced, tuple(sorted(first_replies)))


# -- denials: third consecutive refusal of one check says so and names the override


def denial_counts(handle: BinaryIO, path: Path) -> dict[str, int]:
    """Counts keyed by check; a corrupt file reads as empty (the refusal still stands)."""
    handle.seek(0)
    data = handle.read(BLOCK_BYTES + 1)
    counts: dict[str, int] = {}
    if not data:
        return counts  # the lock created the file a moment ago; empty means zero
    try:
        if len(data) > BLOCK_BYTES:
            raise ValueError("over 1 MB")
        loaded: object = json.loads(data)
        rows = as_object(field(loaded, "counts"))
        if rows is None:
            raise ValueError("counts missing")
        for key in DENIAL_KEYS:
            value = rows.get(key)
            if isinstance(value, bool) or not isinstance(value, int) or value < 0:
                raise ValueError(f"count {key} is not a count")
            counts[key] = value
    except (ValueError, TypeError) as error:
        print(f"guard: note: {path} unreadable ({error}); counts reset", file=sys.stderr)
    return counts


def write_counts(handle: BinaryIO, counts: dict[str, int]) -> None:
    record = {"version": CACHE_VERSION, "counts": {key: counts[key] for key in DENIAL_KEYS}}
    handle.seek(0)
    handle.truncate()
    handle.write(json.dumps(record).encode() + b"\n")
    handle.flush()


def denial_bump(main_path: Path, key: str) -> int:
    """Count a refusal of one check; the caller shows the escalated text at 3 or more."""
    assert key in DENIAL_KEYS, key
    path = main_path.with_suffix("") / DENIALS_NAME
    with locked(path) as handle:
        counts = denial_counts(handle, path)
        for known in DENIAL_KEYS:
            counts.setdefault(known, 0)  # a hand-shortened file normalizes, not corrupts
        counts[key] += 1
        write_counts(handle, counts)
        value = counts[key]
    return value


def denial_clear(main_path: Path, key: str) -> None:
    """A passed check resets its counter; a write failure only risks one extra refusal."""
    assert key in DENIAL_KEYS, key
    path = main_path.with_suffix("") / DENIALS_NAME
    try:
        with locked(path) as handle:
            counts = denial_counts(handle, path)
            if counts.get(key, 0) == 0:
                return
            counts[key] = 0
            write_counts(handle, counts)
    except (OSError, Refusal) as error:
        print(f"guard: note: {path} not cleared ({error})", file=sys.stderr)


# -- launch holds: launches in one message all read the spend from before any of them ran


@dataclass(frozen=True)
class Hold:
    at: datetime.datetime
    dollars: float


@contextlib.contextmanager
def locked(path: Path) -> Generator[BinaryIO, None, None]:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a+b") as handle:  # the lock goes when the file closes, even on a crash
        for _ in range(LOCK_TRIES_MAX):
            try:
                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                time.sleep(LOCK_POLL_SECONDS)
        else:
            raise Refusal(f"refused: {path} stayed locked; fix: retry the launch")
        yield handle


def read_holds(handle: BinaryIO, path: Path) -> list[Hold]:
    handle.seek(0)
    data = handle.read(BLOCK_BYTES + 1)
    try:
        if len(data) > BLOCK_BYTES:
            raise ValueError("over 1 MB")
        raws = [raw for raw in data.split(b"\n") if raw]
        holds: list[Hold] = []
        for index, raw in enumerate(raws):
            record = parse_line(raw, index == len(raws) - 1)
            if record is None:
                continue  # a hook killed mid-write; that hold is lost, the rest stand
            dollars = record.get("dollars")
            if isinstance(dollars, bool) or not isinstance(dollars, (int, float)) or dollars < 0:
                raise ValueError(f"line {index + 1} has no dollars")
            holds.append(Hold(timestamp_of(record), float(dollars)))
    except (ValueError, TypeError) as error:
        raise Refusal(f"refused: {path} unreadable: {error}; fix: delete it") from error
    return holds


def open_holds(holds: list[Hold], replies: tuple[datetime.datetime, ...]) -> list[Hold]:
    """Holds no sub-agent reply has answered: each reply answers the oldest hold before it."""
    waiting = sorted(holds, key=lambda hold: hold.at)
    for reply in sorted(replies):
        if waiting and waiting[0].at <= reply:
            waiting.pop(0)
    assert len(waiting) <= len(holds), (waiting, holds)
    return waiting


def launch_cap_of(main_path: Path) -> int | None:
    """Active-launch cap from the newest typed 'launch cap <N>' or 'launch cap off' line;
    None = off. A typed 0 is treated as 1: a cap of zero would refuse even the first
    launch of a fresh session, which no one typing the line wants. Larger values clamp
    to HOLDS_MAX, which refuses by loop-guard anyway."""
    size_bytes = checked_size(main_path, MAIN_BYTES_MAX)
    for index, raw in enumerate(lines_reversed(main_path, size_bytes)):
        if b'"human"' not in raw:
            continue
        record = parse_line(raw, index == 0)
        text = None if record is None else typed_text(record)
        if text is None:
            continue
        match = LAUNCH_CAP_PATTERN.fullmatch(first_line(text))
        if match is None:
            continue
        value = match.group(1).lower()
        return None if value == "off" else max(1, min(int(value), HOLDS_MAX))
    return LAUNCH_CAP_DEFAULT


def brief_refusal(refusals: int) -> Refusal:
    if refusals >= DENIALS_ESCALATE_AFTER:
        return Refusal(
            "refused (3rd consecutive denial): sub-agent brief still missing scope or"
            " output bound; fix: add scope + output format, or include"
            f" {BRIEF_BYPASS_TOKEN} in the launch prompt to override intentionally"
        )
    return Refusal(
        "refused: sub-agent brief missing scope or output bound; fix: state the objective"
        " (>=40 chars) and an explicit output format, scope, or round/word limit"
    )


def check_brief(main_path: Path, prompt: str | None, subagent_type: object, waiting: int) -> None:
    """A launch needs a real brief, unless the prompt carries the bypass token or it is a
    scoped Explore launch with nothing else outstanding."""
    if prompt is not None and BRIEF_BYPASS_TOKEN in prompt:
        denial_clear(main_path, "agent:brief")
        return
    if subagent_type == "Explore" and waiting == 0:
        denial_clear(main_path, "agent:brief")
        return
    ok = (
        prompt is not None
        and len(prompt.strip()) >= BRIEF_CHARS_MIN
        and BRIEF_BOUND_PATTERN.search(prompt) is not None
    )
    if ok:
        denial_clear(main_path, "agent:brief")
        return
    raise brief_refusal(denial_bump(main_path, "agent:brief"))


def check_launch_cap(main_path: Path, launch_cap: int | None, waiting: list[Hold]) -> None:
    if launch_cap is None:  # 'launch cap off'
        denial_clear(main_path, "agent:launch_cap")
        return
    if len(waiting) < launch_cap:
        denial_clear(main_path, "agent:launch_cap")
        return
    refusals = denial_bump(main_path, "agent:launch_cap")
    cap = f"{launch_cap}" if launch_cap != HOLDS_MAX else f"{HOLDS_MAX} (the max)"
    if refusals >= DENIALS_ESCALATE_AFTER:
        raise Refusal(
            f"refused (3rd consecutive denial): {len(waiting)} active launches at cap"
            f" ({cap}); fix: wait for replies, or user types 'launch cap <N>' or"
            " 'launch cap off' to override"
        )
    raise Refusal(
        f"refused: {len(waiting)} active sub-agent launches reached launch cap"
        f" ({cap}); fix: wait for open sub-agents to finish, or user types 'launch cap <N>'"
    )


def hold_launch(
    main_path: Path,
    spend: Spend,
    floor: float,
    budget: Budget,
    prompt: str | None,
    subagent_type: object,
    launch_cap: int | None,
) -> float:
    """Refuse on brief, launch cap, or budget; else hold this launch's floor. Returns
    the dollars other launches hold."""
    assert budget.dollars is not None and budget.since is not None, budget
    path = main_path.with_suffix("") / LEDGER_NAME
    now = datetime.datetime.now(datetime.timezone.utc)
    with locked(path) as handle:
        recent = [
            hold
            for hold in read_holds(handle, path)
            if (now - hold.at).total_seconds() < HOLD_SECONDS_MAX
        ]
        waiting = open_holds(recent, spend.first_replies)
        if len(waiting) >= HOLDS_MAX:
            raise Refusal(
                f"refused: {len(waiting)} launches in {HOLD_SECONDS_MAX // 60} minutes with no"
                f" reply yet; fix: wait for them, or delete {path}"
            )
        check_brief(main_path, prompt, subagent_type, len(waiting))
        check_launch_cap(main_path, launch_cap, waiting)
        held = sum(hold.dollars for hold in waiting if hold.at >= budget.since)
        if spend.dollars + held + floor > budget.dollars:
            refusals = denial_bump(main_path, "agent:budget")
            if refusals >= DENIALS_ESCALATE_AFTER:
                raise Refusal(
                    f"refused (3rd consecutive denial): spend ${spend.dollars:.2f} +"
                    f" ${held:.2f} held + ${floor:.2f} floor exceeds ${budget.dollars:.2f};"
                    " fix: stop calling tools and ask the user to type 'budget $N' or"
                    " 'budget off'"
                )
            fix = (
                "end a reply with 'proposed budget $N' for the user to approve, or the user"
                " types 'budget $N'"
                if budget.default
                else "user types a higher 'budget $N' line"
            )
            raise Refusal(
                f"refused: spend ${spend.dollars:.2f} + ${held:.2f} held by launches not yet"
                f" replying + launch floor ${floor:.2f} is over the budget; spent"
                f" ${spend.dollars:.2f} of ${budget.dollars:.2f}; fix: {fix}"
            )
        denial_clear(main_path, "agent:budget")
        kept = [*waiting, Hold(now, floor)]
        handle.seek(0)
        handle.truncate()
        handle.write(b"".join(hold_line(hold) for hold in kept))
        handle.flush()
    return held


def hold_line(hold: Hold) -> bytes:
    record = {"timestamp": hold.at.isoformat(), "dollars": round(hold.dollars, 6)}
    return json.dumps(record).encode() + b"\n"


def run_agent(hook_input: Record) -> str:
    main_path = main_transcript(hook_input)
    prices = load_prices(PRICES_PATH)
    model = resolve_model(hook_input, main_path)
    launch = rates_for_launch(model, prices)
    check_ceiling(model, launch.rates, prices)
    if flat_rate_paused(hook_input):
        # never silent: the pause shows in the session log at every launch
        return f"guard: flat-rate pause active (ceiling still enforced); model {model}"
    prompt = field(hook_input, "tool_input", "prompt")
    subagent_type = field(hook_input, "tool_input", "subagent_type")
    note = f"model {model}" + ("" if launch.priced else " (unpriced, family rates)")
    budget = budget_line(main_path)
    if budget.ignored:  # say so, or the user thinks their "yes" raised the cap
        note += (
            f"; {budget.ignored} approved proposal(s) ignored: a typed budget line wins,"
            " so type a new 'budget $N' to change it"
        )
    if budget.off:
        return f"guard: budget off; {note}"
    if budget.dollars is None or budget.since is None:
        budget = Budget(DEFAULT_BUDGET_DOLLARS, False, EPOCH, default=True)
    assert budget.since is not None, budget
    spend = spend_usd(
        subagent_files(main_path),
        budget.since,
        prices,
        main_path.with_suffix("") / CACHE_NAME,
    )
    floor = floor_usd(launch.rates, prices)
    try:
        held = hold_launch(
            main_path,
            spend,
            floor,
            budget,
            prompt if isinstance(prompt, str) else None,
            subagent_type,
            launch_cap_of(main_path),
        )
    except Refusal as refusal:
        raise Refusal(f"{refusal}; {note}") from refusal
    if budget.default:
        since = f"session start (no budget line: default ${DEFAULT_BUDGET_DOLLARS:.2f})"
    elif budget.approved:
        since = "first approved proposal"
    else:
        since = "budget line"
    return (
        f"guard: ${spend.dollars:.2f} of ${budget.dollars:.2f} since {since}, {spend.files}"
        f" files, {spend.messages} messages, {spend.unpriced} unpriced, ${held:.2f} held; {note}"
    )


# -- entry


def read_hook_input() -> Record:
    raw = sys.stdin.buffer.read(STDIN_BYTES_MAX + 1)
    if len(raw) > STDIN_BYTES_MAX:
        raise Refusal("refused: hook input over 16 MB; fix: a shorter launch prompt")
    record = parse_line(raw, False)
    if record is None:
        raise Refusal("refused: hook input is not a JSON object; fix: check the hook setup")
    return record


def main(argv: list[str]) -> int:
    mode = argv[1] if len(argv) == 2 else ""
    try:
        if mode == "agent":
            output = run_agent(read_hook_input())
        elif mode == "turn":
            output = run_turn(read_hook_input())
        else:
            raise Refusal(f"refused: unknown mode {mode!r}; fix: use 'agent' or 'turn'")
    except Refusal as refusal:
        print(f"guard: {refusal}", file=sys.stderr)
        return 2
    except Exception as error:  # noqa: BLE001 -- any crash is reported, never raised
        if mode == "turn":  # a broken turn cap must not lock every tool call
            print(
                f"guard: turn cap skipped, internal error: {type(error).__name__}: {error}",
                file=sys.stderr,
            )
            return 0
        print(  # fail closed for launches: a crash refuses, with the error shown
            f"guard: refused: internal error: {type(error).__name__}: {error};"
            f" fix: see the guards plugin's scripts/guard.py, or /plugin disable guards",
            file=sys.stderr,
        )
        return 2
    if output:
        print(output)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
