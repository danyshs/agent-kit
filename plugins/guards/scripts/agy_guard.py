#!/usr/bin/env python3
"""Native PreToolUse guards for Antigravity.

agy_guard.py agent -> on invoke_subagent: brief check, parallel launch cap, and (when the
                      resolved model matches a Claude family in prices.json) model ceiling
                      and subagent dollar budget. Holds live in artifactDirectoryPath/scratch/
                      and release as soon as sibling subagents emit a PLANNER_RESPONSE.
agy_guard.py turn  -> on every tool call (*): turn token cap across PLANNER_RESPONSE events
                      since the last USER_INPUT (10M default, GUARD_TURN_CAP or "turn cap Nm").

Protocol: Antigravity treats any non-zero exit as a hook crash that fails open. Every decision
exits 0 with strict protojson on stdout: `{}` to allow, `{"decision": "deny", "reason": "..."}`
to refuse. Internal crashes fail closed in `agent` mode and fail open in `turn` mode.
Standard library only; runs on python 3.9+.
"""

from __future__ import annotations

import contextlib
import datetime
import fcntl
import hashlib
import json
import os
import re
import sys
import tempfile
import time
from collections.abc import Generator, Iterator
from dataclasses import dataclass
from pathlib import Path
from typing import cast

MEGABYTE = 1024 * 1024
MAIN_BYTES_MAX = 512 * MEGABYTE
SUBAGENT_BYTES_MAX = 64 * MEGABYTE
SUBAGENT_FILES_MAX = 64
STDIN_BYTES_MAX = 16 * MEGABYTE
TOKENS_PER_MILLION = 1_000_000
TURN_CAP_DEFAULT = 10 * TOKENS_PER_MILLION
TURN_CAP_MILLIONS_MAX = 100
RATE_NAMES = ("in", "cw5m", "cw1h", "cr", "out")
PRICES_PATH = Path(__file__).resolve().with_name("prices.json")

BUDGET_PATTERN = re.compile(r"budget\s+(\$?\d+(?:\.\d{1,2})?|off)", re.IGNORECASE)
PROPOSAL_PATTERN = re.compile(r"proposed\s+budget\s+\$(\d+(?:\.\d{1,2})?)", re.IGNORECASE)
APPROVAL_PATTERN = re.compile(
    r"\b(yes|ok|okay|sure|approve|approved|go|go on|go ahead|continue|proceed|do it|keep going"
    r"|sounds good|lgtm)\b",
    re.IGNORECASE,
)
VETO_PATTERN = re.compile(
    r"\?|\$|\b(no|not|don't|dont|wait|but|stop|hold|cancel|instead)\b", re.IGNORECASE
)
APPROVAL_CHARS_MAX = 120
PROPOSAL_DOLLARS_MAX = 20.0
DEFAULT_BUDGET_DOLLARS = 10.0

BRIEF_CHARS_MIN = 40
BRIEF_BOUND_PATTERN = re.compile(
    r"\b(return|output|format|limit|max|rounds?|words?|lines?|scope|files?)\b", re.IGNORECASE
)
BRIEF_BYPASS_TOKEN = "GUARD_BYPASS_BRIEF=1"
LAUNCH_CAP_DEFAULT = 4
LAUNCH_CAP_PATTERN = re.compile(r"launch\s+cap\s+(\d{1,2}|off)", re.IGNORECASE)
TURN_CAP_PATTERN = re.compile(r"turn\s+cap\s+(\d{1,3}m|off)", re.IGNORECASE)
TURN_CAP_ENV = "GUARD_TURN_CAP"

HOLD_SECONDS_MAX = 600
HOLDS_MAX = 64
LOCK_TRIES_MAX = 100
LOCK_POLL_SECONDS = 0.02
DENIAL_KEYS = ("agent:brief", "agent:launch_cap", "agent:budget", "turn:cap")
DENIALS_ESCALATE_AFTER = 3
SESSION_ID_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
EFFORT_SUFFIX_RE = re.compile(r"-(?:tiered-)?(?:low|medium|high|xhigh)$")
USER_REQUEST_RE = re.compile(r"<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>", re.DOTALL)

Record = dict[str, object]


class Refusal(Exception):
    """A decision to refuse; emitted as protojson deny with 'guard: ' prefix."""


def as_object(value: object) -> Record | None:
    if not isinstance(value, dict):
        return None
    typed = cast("dict[object, object]", value)
    return {str(k): v for k, v in typed.items()}


def field(value: object, *keys: str) -> object:
    for key in keys:
        rec = as_object(value)
        if rec is None:
            return None
        value = rec.get(key)
    return value


def nonneg_int(value: object) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        return 0
    return value


def parse_iso(stamp: object) -> datetime.datetime | None:
    if not isinstance(stamp, str) or not stamp:
        return None
    zoned = stamp[:-1] + "+00:00" if stamp.endswith("Z") else stamp
    try:
        parsed = datetime.datetime.fromisoformat(zoned)
    except ValueError:
        return None
    return parsed if parsed.tzinfo is not None else None


def first_line(text: str) -> str:
    return text.split("\n", 1)[0].strip()


def unwrap_user_request(text: str) -> str:
    """Strip Antigravity's `<USER_REQUEST>...</USER_REQUEST>` envelope and trailing metadata."""
    match = USER_REQUEST_RE.search(text)
    return match.group(1) if match is not None else text


# -- prices


@dataclass(frozen=True)
class Prices:
    ceiling: str
    floor_tokens: int
    aliases: dict[str, str]
    families: dict[str, str]
    models: dict[str, dict[str, float]]


def _string_map(value: object, label: str) -> dict[str, str]:
    obj = as_object(value)
    if obj is None:
        raise ValueError(f"{label} is not an object")
    out: dict[str, str] = {}
    for k, v in obj.items():
        if not isinstance(v, str):
            raise ValueError(f"{label}.{k} is not a string")
        out[k] = v
    return out


def _rate_table(value: object) -> dict[str, dict[str, float]]:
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
            floor_tokens=nonneg_int(field(data, "floor_tokens")),
            aliases=_string_map(field(data, "aliases"), "aliases"),
            families=_string_map(field(data, "families"), "families"),
            models=_rate_table(field(data, "models")),
        )
        for target in (prices.ceiling, *prices.aliases.values(), *prices.families.values()):
            if target not in prices.models:
                raise ValueError(f"{target} has no rates")
        if prices.floor_tokens == 0:
            raise ValueError("floor_tokens is missing or zero")
    except (OSError, ValueError, TypeError) as error:
        raise Refusal(f"refused: {path} unreadable: {error}; fix: correct {path}") from error
    return prices


def claude_rates_for(model: str, prices: Prices) -> dict[str, float] | None:
    """Rates if `model` is a Claude model in prices.json; fail closed on unknown `claude-*`."""
    norm = model.strip().lower()
    if not norm:
        return None
    mapped = prices.aliases.get(norm, norm)
    if mapped in prices.models:
        return prices.models[mapped]
    # Antigravity appends effort tiers (e.g. claude-fable-5-1-high, claude-opus-5-5-medium)
    base = EFFORT_SUFFIX_RE.sub("", mapped)
    if base in prices.models:
        return prices.models[base]
    for prefix, family_id in prices.families.items():
        if base.startswith(prefix.lower()):
            return prices.models[family_id]
    if base.startswith("claude-"):
        raise Refusal(f"refused: unknown model {model}; fix: add it to {PRICES_PATH}")
    return None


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


# -- state directory (artifactDirectoryPath/scratch/ or tempdir fallback)


def state_dir_for(hook_input: Record) -> Path:
    art = hook_input.get("artifactDirectoryPath")
    if isinstance(art, str) and art.strip():
        target = Path(art) / "scratch"
    else:
        cid = hook_input.get("conversationId")
        key = cid if isinstance(cid, str) and cid else "none"
        digest = hashlib.sha256(key.encode()).hexdigest()[:16]
        target = Path(tempfile.gettempdir()) / f"agy-guard-{digest}"
    target.mkdir(parents=True, exist_ok=True)
    return target


@contextlib.contextmanager
def state_lock(state_dir: Path) -> Generator[None, None, None]:
    lock_path = state_dir / "agy-guard.lock"
    with lock_path.open("a+", encoding="utf-8") as handle:
        acquired = False
        for _ in range(LOCK_TRIES_MAX):
            try:
                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                acquired = True
                break
            except BlockingIOError:
                time.sleep(LOCK_POLL_SECONDS)
        if not acquired:
            raise Refusal("refused: could not lock guard state; fix: retry the launch")
        try:
            yield
        finally:
            fcntl.flock(handle.fileno(), fcntl.LOCK_UN)


def load_denials(state_dir: Path) -> dict[str, int]:
    path = state_dir / "agy-guard-denials.json"
    try:
        data: object = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    rows = as_object(field(data, "counts"))
    out: dict[str, int] = {}
    for key in DENIAL_KEYS:
        val = None if rows is None else rows.get(key)
        if val is None:
            out[key] = 0
        elif isinstance(val, bool) or not isinstance(val, int) or val < 0:
            return {}
        else:
            out[key] = val
    return out


def save_denials(state_dir: Path, counts: dict[str, int]) -> None:
    path = state_dir / "agy-guard-denials.json"
    try:
        path.write_text(
            json.dumps({"version": 1, "counts": counts}, separators=(",", ":")),
            encoding="utf-8",
        )
    except OSError as error:
        print(f"guard: note: {path} not saved ({error})", file=sys.stderr)


def denial_bump(state_dir: Path, key: str) -> int:
    counts = load_denials(state_dir)
    counts[key] = counts.get(key, 0) + 1
    save_denials(state_dir, counts)
    return counts[key]


def denial_clear(state_dir: Path, key: str) -> None:
    counts = load_denials(state_dir)
    if counts.get(key, 0) == 0:
        return
    counts[key] = 0
    save_denials(state_dir, counts)


def refusal_for(state_dir: Path, key: str, plain: str, escalated: str) -> Refusal:
    if denial_bump(state_dir, key) >= DENIALS_ESCALATE_AFTER:
        return Refusal(escalated)
    return Refusal(plain)


# -- transcript scanning


@dataclass
class TranscriptSummary:
    latest_model: str
    budget_dollars: float | None  # None when budget_off is True
    budget_off: bool
    launch_cap: int | None  # None when off
    turn_cap: int | None  # None when off
    turn_tokens: int


def proposal_dollars(text: str) -> float | None:
    lines = [line.strip().strip("`*").strip() for line in text.split("\n")]
    lines = [line for line in lines if line]
    if not lines:
        return None
    match = PROPOSAL_PATTERN.fullmatch(lines[-1])
    if match is None:
        return None
    dollars = float(match.group(1))
    return dollars if 0 < dollars <= PROPOSAL_DOLLARS_MAX else None


def is_approval(text: str) -> bool:
    reply = text.strip()
    if "\n" in reply or len(reply) > APPROVAL_CHARS_MAX:
        return False
    if VETO_PATTERN.search(reply):
        return False
    return APPROVAL_PATTERN.search(reply) is not None


def default_turn_cap() -> int | None:
    raw = os.environ.get(TURN_CAP_ENV, "").strip().lower()
    if not raw:
        return TURN_CAP_DEFAULT
    if raw == "off":
        return None
    if raw.endswith("m") and raw[:-1].isdigit():
        millions = int(raw[:-1])
        if 0 < millions <= TURN_CAP_MILLIONS_MAX:
            return millions * TOKENS_PER_MILLION
    return TURN_CAP_DEFAULT


def iter_jsonl(path: Path, bytes_max: int) -> Iterator[Record]:
    if not path.is_file():
        return
    size = path.stat().st_size
    if size > bytes_max:
        raise Refusal(f"refused: {path.name} exceeds {bytes_max // MEGABYTE} MB limit")
    with path.open("rb") as handle:
        raw_bytes = handle.read(bytes_max + 1)
    if len(raw_bytes) > bytes_max:
        raise Refusal(f"refused: {path.name} grew past {bytes_max // MEGABYTE} MB limit")
    lines = raw_bytes.splitlines()
    for idx, raw in enumerate(lines):
        if not raw.strip():
            continue
        try:
            decoded: object = json.loads(raw)
        except ValueError:
            if idx == len(lines) - 1:
                continue  # half-written tail line
            continue
        rec = as_object(decoded)
        if rec is not None:
            yield rec


def scan_main_transcript(path: Path | None) -> TranscriptSummary:
    latest_model = ""
    budget_dollars: float | None = DEFAULT_BUDGET_DOLLARS
    budget_off = False
    launch_cap: int | None = LAUNCH_CAP_DEFAULT
    turn_cap: int | None = default_turn_cap()
    turn_tokens = 0
    last_proposal: float | None = None
    if path is None or not path.is_file():
        return TranscriptSummary(
            latest_model, budget_dollars, budget_off, launch_cap, turn_cap, turn_tokens
        )
    for rec in iter_jsonl(path, MAIN_BYTES_MAX):
        ev_type = rec.get("type")
        if ev_type == "PLANNER_RESPONSE":
            model = rec.get("model")
            if isinstance(model, str) and model.strip():
                latest_model = model.strip()
            content = rec.get("content")
            if isinstance(content, str) and content.strip():
                last_proposal = proposal_dollars(content)
            turn_tokens += (
                nonneg_int(rec.get("input_tokens"))
                + nonneg_int(rec.get("output_tokens"))
                + nonneg_int(rec.get("cache_read_tokens"))
            )
        elif ev_type == "USER_INPUT":
            turn_tokens = 0
            content = rec.get("content")
            text = unwrap_user_request(content) if isinstance(content, str) else ""
            head = first_line(text)
            bm = BUDGET_PATTERN.fullmatch(head)
            if bm is not None:
                val = bm.group(1).lower()
                if val == "off":
                    budget_off, budget_dollars = True, None
                else:
                    budget_off, budget_dollars = False, float(val.lstrip("$"))
                last_proposal = None
                continue
            lm = LAUNCH_CAP_PATTERN.fullmatch(head)
            if lm is not None:
                val = lm.group(1).lower()
                launch_cap = None if val == "off" else int(val)
                last_proposal = None
                continue
            tm = TURN_CAP_PATTERN.fullmatch(head)
            if tm is not None:
                val = tm.group(1).lower()
                if val == "off":
                    turn_cap = None
                else:
                    millions = int(val[:-1])
                    if 0 < millions <= TURN_CAP_MILLIONS_MAX:
                        turn_cap = millions * TOKENS_PER_MILLION
                last_proposal = None
                continue
            if last_proposal is not None and is_approval(text):
                budget_off, budget_dollars = False, last_proposal
            last_proposal = None
    return TranscriptSummary(
        latest_model, budget_dollars, budget_off, launch_cap, turn_cap, turn_tokens
    )


def scan_subagents(
    transcript_path: Path | None, prices: Prices
) -> tuple[list[datetime.datetime], float]:
    """(first PLANNER_RESPONSE timestamps, Claude spend USD) across sibling subagents."""
    if transcript_path is None:
        return [], 0.0
    sess_dir = transcript_path.parent.parent.parent
    sub_dir = sess_dir / ".system_generated" / "subagents"
    if not sub_dir.is_dir():
        return [], 0.0
    brain_dir = sess_dir.parent
    first_replies: list[datetime.datetime] = []
    spend_usd = 0.0
    seen: set[str] = set()
    for meta_path in sorted(sub_dir.glob("*.json"))[:SUBAGENT_FILES_MAX]:
        try:
            meta_raw: object = json.loads(meta_path.read_text(encoding="utf-8", errors="replace"))
        except (OSError, ValueError):
            continue
        cid = field(meta_raw, "conversationId")
        if not isinstance(cid, str) or SESSION_ID_RE.fullmatch(cid) is None or cid in seen:
            continue
        seen.add(cid)
        sub_transcript = brain_dir / cid / ".system_generated" / "logs" / "transcript.jsonl"
        if not sub_transcript.is_file():
            continue
        earliest: datetime.datetime | None = None
        for rec in iter_jsonl(sub_transcript, SUBAGENT_BYTES_MAX):
            if rec.get("type") != "PLANNER_RESPONSE":
                continue
            ts = parse_iso(rec.get("created_at"))
            if ts is not None and (earliest is None or ts < earliest):
                earliest = ts
            model = rec.get("model")
            if isinstance(model, str):
                rates = claude_rates_for(model, prices)
                if rates is not None:
                    spend_usd += (
                        nonneg_int(rec.get("input_tokens")) * rates["in"]
                        + nonneg_int(rec.get("cache_read_tokens")) * rates["cr"]
                        + nonneg_int(rec.get("output_tokens")) * rates["out"]
                    ) / TOKENS_PER_MILLION
        if earliest is not None:
            first_replies.append(earliest)
    return first_replies, spend_usd


# -- launch holds ledger


@dataclass(frozen=True)
class Hold:
    ts: datetime.datetime
    floor_dollars: float


def load_holds(state_dir: Path, now: datetime.datetime) -> list[Hold]:
    path = state_dir / "agy-guard-launches.jsonl"
    if not path.is_file():
        return []
    cutoff = now - datetime.timedelta(seconds=HOLD_SECONDS_MAX)
    holds: list[Hold] = []
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return []
    for raw in lines[-HOLDS_MAX * 2 :]:
        if not raw.strip():
            continue
        try:
            obj = as_object(json.loads(raw))
        except ValueError:
            continue
        if obj is None:
            continue
        ts = parse_iso(obj.get("ts"))
        floor_raw = obj.get("floor_dollars")
        if (
            ts is None
            or ts < cutoff
            or isinstance(floor_raw, bool)
            or not isinstance(floor_raw, (int, float))
            or floor_raw < 0
        ):
            continue
        holds.append(Hold(ts, float(floor_raw)))
    return holds[-HOLDS_MAX:]


def active_holds(holds: list[Hold], first_replies: list[datetime.datetime]) -> list[Hold]:
    """Drop each hold matched 1-to-1 with a subagent first reply at or after the hold."""
    replies = sorted(first_replies)
    remaining: list[Hold] = []
    r_idx = 0
    for hold in sorted(holds, key=lambda h: h.ts):
        while r_idx < len(replies) and replies[r_idx] < hold.ts:
            r_idx += 1
        if r_idx < len(replies):
            r_idx += 1  # this reply released the hold
        else:
            remaining.append(hold)
    return remaining


def save_holds(state_dir: Path, holds: list[Hold]) -> None:
    path = state_dir / "agy-guard-launches.jsonl"
    rows = [
        json.dumps(
            {
                "ts": h.ts.astimezone(datetime.timezone.utc).isoformat().replace("+00:00", "Z"),
                "floor_dollars": round(h.floor_dollars, 6),
            },
            separators=(",", ":"),
        )
        for h in holds[-HOLDS_MAX:]
    ]
    path.write_text(("\n".join(rows) + "\n") if rows else "", encoding="utf-8")


# -- modes


def check_brief(state_dir: Path, prompt: object) -> None:
    text = prompt if isinstance(prompt, str) else ""
    if BRIEF_BYPASS_TOKEN in text:
        denial_clear(state_dir, "agent:brief")
        return
    if len(text.strip()) < BRIEF_CHARS_MIN or BRIEF_BOUND_PATTERN.search(text) is None:
        raise refusal_for(
            state_dir,
            "agent:brief",
            f"refused: subagent brief is too short (<{BRIEF_CHARS_MIN} chars) or missing an"
            " explicit bound (return/output/limit/max/words/files/scope); fix: tighten the prompt",
            "refused (3rd consecutive denial): brief missing length/bound; fix: include scope"
            f" and output bound, or add '{BRIEF_BYPASS_TOKEN}' in the prompt to override",
        )
    denial_clear(state_dir, "agent:brief")


def resolve_model(hook_input: Record, summary: TranscriptSummary) -> str:
    requested = field(hook_input, "toolCall", "args", "Model")
    if isinstance(requested, str) and requested.strip() and requested.strip().lower() != "inherit":
        return requested.strip()
    # check newest PLANNER_RESPONSE.model FIRST so modelName="auto" never masks a Claude parent
    if summary.latest_model:
        return summary.latest_model
    fallback = hook_input.get("modelName")
    return fallback.strip() if isinstance(fallback, str) else ""


def run_agent_mode(hook_input: Record, now: datetime.datetime) -> None:
    prices = load_prices(PRICES_PATH)
    state_dir = state_dir_for(hook_input)
    t_raw = hook_input.get("transcriptPath")
    t_path = Path(t_raw) if isinstance(t_raw, str) and t_raw else None
    prompt = field(hook_input, "toolCall", "args", "Prompt")
    check_brief(state_dir, prompt)
    summary = scan_main_transcript(t_path)
    model = resolve_model(hook_input, summary)
    rates = claude_rates_for(model, prices)
    if rates is not None:
        check_ceiling(model, rates, prices)
    new_floor = floor_usd(rates, prices) if rates is not None else 0.0
    first_replies, sub_spend = scan_subagents(t_path, prices)
    with state_lock(state_dir):
        current = active_holds(load_holds(state_dir, now), first_replies)
        if summary.launch_cap is not None and len(current) >= summary.launch_cap:
            raise refusal_for(
                state_dir,
                "agent:launch_cap",
                f"refused: {len(current)} subagent launches active (cap {summary.launch_cap});"
                " fix: wait for active subagents or ask user for 'launch cap N'",
                f"refused (3rd consecutive denial): {len(current)} active launches at cap"
                f" {summary.launch_cap}; fix: ask user to type 'launch cap N' or 'launch cap off'",
            )
        denial_clear(state_dir, "agent:launch_cap")
        if rates is not None and not summary.budget_off and summary.budget_dollars is not None:
            held_usd = sum(h.floor_dollars for h in current)
            projected = sub_spend + held_usd + new_floor
            if projected > summary.budget_dollars:
                raise refusal_for(
                    state_dir,
                    "agent:budget",
                    f"refused: projected subagent spend ${projected:.2f} exceeds budget"
                    f" ${summary.budget_dollars:.2f}; fix: ask user for 'budget $N' or"
                    " end your message with 'proposed budget $N'",
                    f"refused (3rd consecutive denial): projected ${projected:.2f} > budget"
                    f" ${summary.budget_dollars:.2f}; fix: ask user to type 'budget $N' or"
                    " 'budget off'",
                )
        denial_clear(state_dir, "agent:budget")
        current.append(Hold(now, new_floor))
        save_holds(state_dir, current)


def run_turn_mode(hook_input: Record) -> None:
    state_dir = state_dir_for(hook_input)
    t_raw = hook_input.get("transcriptPath")
    t_path = Path(t_raw) if isinstance(t_raw, str) and t_raw else None
    summary = scan_main_transcript(t_path)
    if summary.turn_cap is not None and summary.turn_tokens > summary.turn_cap:
        cap_m = summary.turn_cap / TOKENS_PER_MILLION
        tok_m = summary.turn_tokens / TOKENS_PER_MILLION
        raise refusal_for(
            state_dir,
            "turn:cap",
            f"refused: turn tokens {tok_m:.2f}M exceed cap {cap_m:.0f}M; fix: wrap up or ask"
            " user to type 'turn cap 20m'",
            f"refused (3rd consecutive denial): turn tokens {tok_m:.2f}M > {cap_m:.0f}M;"
            " fix: ask user to type 'turn cap Nm' or 'turn cap off'",
        )
    denial_clear(state_dir, "turn:cap")


def read_stdin_object() -> Record:
    raw = sys.stdin.buffer.read(STDIN_BYTES_MAX + 1)
    if len(raw) > STDIN_BYTES_MAX:
        raise Refusal("refused: hook input over 16 MB; fix: check the hook setup")
    try:
        decoded: object = json.loads(raw)
    except ValueError as error:
        raise Refusal(
            f"refused: hook input is not JSON ({error}); fix: check the hook setup"
        ) from error
    rec = as_object(decoded)
    if rec is None:
        raise Refusal("refused: hook input is not a JSON object; fix: check the hook setup")
    return rec


def emit_deny(reason: str) -> int:
    print(json.dumps({"decision": "deny", "reason": f"guard: {reason}"}))
    return 0


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    mode = args[0] if args else ""
    if mode not in ("agent", "turn"):
        return emit_deny(f"refused: usage agy_guard.py agent|turn (got {mode!r})")
    try:
        hook_input = read_stdin_object()
        if mode == "agent":
            run_agent_mode(hook_input, datetime.datetime.now(datetime.timezone.utc))
        else:
            run_turn_mode(hook_input)
    except Refusal as refusal:
        return emit_deny(str(refusal))
    except Exception as error:  # noqa: BLE001 -- agent fails closed, turn fails open
        msg = f"python failure: {type(error).__name__}: {error}"
        print(f"guard: {msg}", file=sys.stderr)
        if mode == "agent":
            return emit_deny(msg)
        print("{}")
        return 0
    print("{}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
