"""Rhino-Owl launcher: the only way a rhino or the Owl starts.

Rule and usage: the rhino-owl rule and skill. Supports both Claude Code (`claude -p`) and
Antigravity (`agy -p`), auto-detected from `--session` or chosen with `--harness`. Each rhino
runs headless in its own git worktree with a sandbox, deny list and push fence; its transcript
is copied where guard.py / agy_guard.py counts it.

  rhino.py launch --sheet PATH --session ID [--harness auto|claude|agy] [--user-present]
  rhino.py owl    --sheet PATH --session ID [--harness auto|claude|agy] [--user-present]
  rhino.py remove --sheet PATH        (only after the user accepts the Owl's rows)

Model aliases map automatically across harnesses (Opus <-> Neon, Sonnet <-> Helium, Haiku <->
Hydrogen). Rhinos start bare on Claude; a sheet's opt-in "scaffolding" key loads chosen settings
and rule files into rhinos, at the cost of each rhino's cap.

Exit 0 ok, 1 a run or git step failed, 2 refused (bad sheet, budget, model). Standard library
only; runs on python 3.9.
"""

from __future__ import annotations

import concurrent.futures
import datetime
import importlib.machinery
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType
from typing import cast

HERE = Path(__file__).resolve().parent


def _resolve_guard_file(filename: str, env_var: str) -> Path:
    """The guards plugin's copy when this tree has it, else the synced local copy."""
    override = os.environ.get(env_var)
    if override:
        return Path(override)
    sibling = HERE.parents[2] / "guards" / "scripts" / filename
    if sibling.is_file():
        return sibling
    return HERE / filename  # a synced copy of the guards plugin's, for standalone checkouts


GUARD_PATH = _resolve_guard_file("guard.py", "AGENT_KIT_GUARD_PATH")
AGY_GUARD_PATH = _resolve_guard_file("agy_guard.py", "AGENT_KIT_AGY_GUARD_PATH")
OWL_BRIEF_PATH = HERE.parent / "brief" / "owl-brief.md"
HARNESSES = ("auto", "claude", "agy")
RHINOS_MAX = 4  # same as the 4-launches-per-message rule
CAP_USD_MIN = 0.50  # a headless sonnet start costs ~$0.18 before any work (measured)
CAP_USD_MAX = 10.0
FIELD_CHARS_MAX = 2000
RUN_TIMEOUT_S = 7200  # wall clock per run, on top of the dollar cap; headless turns here run
# 4-8 min each, so a 1800 s limit (about 6 turns) timed out every run (2026-11-28)
GIT_TIMEOUT_S = 30
SHEET_BYTES_MAX = 256 * 1024
NAME_PATTERN = re.compile(r"[a-z0-9][a-z0-9-]{0,31}")
SESSION_PATTERN = re.compile(r"[A-Za-z0-9_-]{1,64}")
ROW_FIELDS = ("name", "question", "direction", "axis", "label", "stop_point", "model")
LABELS = ("frontier", "control")
# no CLAUDE.md, rules, hooks or MCP, user's or project's: no startup tax
MCP_OFF = ["--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}']
SETTING_SOURCES = ("user", "project", "local")  # what claude --setting-sources accepts
RULE_FILES_MAX = 8
RULE_FILE_BYTES_MAX = 64 * 1024
RULE_BYTES_MAX = 128 * 1024  # all rule files together; each byte is paid on every rhino's start
SANDBOX = {
    "sandbox": {
        "enabled": True,
        "autoAllowBashIfSandboxed": True,
        "allowUnsandboxedCommands": False,
    }
}
ALLOWED_TOOLS = "Bash Read Write Edit Glob Grep WebFetch WebSearch"
DENIED_TOOLS = "Agent Bash(sudo:*) Bash(git push:*) Bash(defaults write:*)"
# best-effort extra guard for Owl only (prefix-matched; git -C can bypass prefix denies)
OWL_DENIED_TOOLS = (
    DENIED_TOOLS
    + " Bash(git commit:*) Bash(git checkout:*) Bash(git reset:*)"
    + " Bash(git switch:*) Bash(git restore:*)"
)
# agy permissions.deny uses command(prefix) without ":*" (verified live 2026-12-24)
AGY_DENIED_RULES = (
    "mcp(*)",
    "command(sudo)",
    "command(git push)",
    "command(defaults write)",
)
AGY_OWL_DENIED_RULES = AGY_DENIED_RULES + (
    "command(git commit)",
    "command(git checkout)",
    "command(git reset)",
    "command(git switch)",
    "command(git restore)",
)
READ_DIRS_MAX = 8
AGY_TRANSCRIPT_SCAN_BYTES_MAX = 4 * 1024 * 1024
AGY_PERM_DENY_PATTERNS = ("permission check failed", "user denied permission")
# Cross-harness model equivalence: Opus <-> Neon, Sonnet <-> Helium, Haiku <-> Hydrogen
AGY_MODEL_ALIASES: dict[str, str] = {
    "opus": "gemini-4-neon-high",
    "neon": "gemini-4-neon-high",
    "neon-low": "gemini-4-neon-low",
    "neon-medium": "gemini-4-neon-medium",
    "neon-high": "gemini-4-neon-high",
    "neon-xhigh": "gemini-4-neon-xhigh",
    "sonnet": "gemini-helium-high",
    "helium": "gemini-helium-high",
    "helium-low": "gemini-helium-low",
    "helium-medium": "gemini-helium-medium",
    "helium-high": "gemini-helium-high",
    "helium-xhigh": "gemini-helium-xhigh",
    "carbon": "gemini-4-carbon-high",
    "carbon-low": "gemini-4-carbon-low",
    "carbon-medium": "gemini-4-carbon-medium",
    "carbon-high": "gemini-4-carbon-high",
    "haiku": "gemini-4-hydrogen-medium",
    "hydrogen": "gemini-4-hydrogen-high",
    "hydrogen-low": "gemini-4-hydrogen-low",
    "hydrogen-medium": "gemini-4-hydrogen-medium",
    "hydrogen-high": "gemini-4-hydrogen-high",
    "hydrogen-xhigh": "gemini-4-hydrogen-xhigh",
    "orchestrator-neon": "gemini-pro-orchestrator-neon",
    "orchestrator": "gemini-pro-orchestrator",
}
CLAUDE_MODEL_ALIASES: dict[str, str] = {
    "neon": "opus",
    "neon-low": "opus",
    "neon-medium": "opus",
    "neon-high": "opus",
    "neon-xhigh": "opus",
    "helium": "sonnet",
    "helium-low": "sonnet",
    "helium-medium": "sonnet",
    "helium-high": "sonnet",
    "helium-xhigh": "sonnet",
    "hydrogen": "haiku",
    "hydrogen-low": "haiku",
    "hydrogen-medium": "haiku",
    "hydrogen-high": "haiku",
    "hydrogen-xhigh": "haiku",
}
AGY_GEMINI_PREFIXES = (
    "gemini-4-neon-",
    "gemini-helium-",
    "gemini-4-carbon-",
    "gemini-4-hydrogen-",
    "gemini-pro-orchestrator",
)
PUSH_FENCE_KEY = "url.rhino-no-push:.pushInsteadOf"  # an empty prefix matches every URL
CAPPED_SUBTYPE = "error_max_budget_usd"  # what claude -p reports when the cap stops it
PROPOSED_TTL_HOURS = 24


class Refused(Exception):
    pass


@dataclass(frozen=True)
class Rhino:
    name: str
    question: str
    direction: str
    axis: str
    label: str
    stop_point: str
    model: str
    cap_usd: float
    device: str | None


@dataclass(frozen=True)
class Scaffolding:
    """Opt-in instructions for rhinos; the default is none, the cheap start."""

    setting_sources: tuple[str, ...]
    rule_files: tuple[str, ...]
    rules_text: str  # the rule files joined, appended to each rhino's system prompt


NO_SCAFFOLDING = Scaffolding((), (), "")


@dataclass(frozen=True)
class Sheet:
    path: Path
    rhinos: list[Rhino]
    owl_model: str
    owl_cap_usd: float
    scaffolding: Scaffolding
    read_dirs: tuple[str, ...] = ()


# -- the launch sheet


def text_field(row: dict[str, object], key: str, where: str) -> str:
    value = row.get(key)
    if not isinstance(value, str) or not value.strip():
        raise Refused(f"{where}: missing {key}")
    if len(value) > FIELD_CHARS_MAX:
        raise Refused(f"{where}: {key} is over {FIELD_CHARS_MAX} characters")
    return value.strip()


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


def cap_field(row: dict[str, object], key: str, where: str) -> float:
    value = row.get(key)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise Refused(f"{where}: {key} must be a number of dollars")
    if not CAP_USD_MIN <= value <= CAP_USD_MAX:
        raise Refused(f"{where}: {key} {value} is outside {CAP_USD_MIN}-{CAP_USD_MAX}")
    return float(value)


def parse_rhino(row: object, index: int) -> Rhino:
    where = f"rhino {index + 1}"
    record = as_object(row)
    if record is None:
        raise Refused(f"{where}: not an object")
    fields = {key: text_field(record, key, where) for key in ROW_FIELDS}
    if not NAME_PATTERN.fullmatch(fields["name"]):
        raise Refused(f"{where}: name must match {NAME_PATTERN.pattern}")
    if fields["label"] not in LABELS:
        raise Refused(f"{where}: label must be frontier or control")
    device = record.get("device")
    if device is not None and (not isinstance(device, str) or not NAME_PATTERN.fullmatch(device)):
        raise Refused(f"{where}: device must match {NAME_PATTERN.pattern}")
    return Rhino(cap_usd=cap_field(record, "cap_usd", where), device=device, **fields)


def read_rule_file(path: Path) -> str:
    if not path.is_file() or path.stat().st_size > RULE_FILE_BYTES_MAX:
        raise Refused(f"rule file {path} is missing or over {RULE_FILE_BYTES_MAX} bytes")
    try:
        return path.read_text()
    except UnicodeDecodeError as err:
        raise Refused(f"rule file {path} is not text: {err}") from err


def parse_scaffolding(raw: dict[str, object], base: Path) -> Scaffolding:
    value = raw.get("scaffolding")
    if value is None:
        return NO_SCAFFOLDING
    scaffolding = as_object(value)
    if scaffolding is None or set(scaffolding) - {"setting_sources", "rule_files"}:
        raise Refused("scaffolding takes only setting_sources and rule_files")
    sources = as_list(scaffolding.get("setting_sources", []))
    files = as_list(scaffolding.get("rule_files", []))
    if sources is None or files is None:
        raise Refused("scaffolding: setting_sources and rule_files are lists")
    names = [source for source in sources if isinstance(source, str) and source in SETTING_SOURCES]
    if len(names) != len(sources) or len(set(names)) != len(names):
        raise Refused(f"setting_sources: drawn from {SETTING_SOURCES}, no repeats")
    paths = [Path(name).expanduser() for name in files if isinstance(name, str) and name]
    if len(paths) != len(files) or len(paths) > RULE_FILES_MAX:
        raise Refused(f"rule_files: up to {RULE_FILES_MAX} non-empty paths")
    if not names and not paths:
        raise Refused("scaffolding is empty; leave it out")
    rules_text = "\n\n".join(read_rule_file(base / path) for path in paths)
    if len(rules_text.encode()) > RULE_BYTES_MAX:
        raise Refused(f"rule files total over {RULE_BYTES_MAX} bytes")
    return Scaffolding(tuple(names), tuple(str(base / path) for path in paths), rules_text)


def parse_read_dirs(raw: dict[str, object]) -> tuple[str, ...]:
    """Optional absolute read-only directories outside the repo (e.g. cached fixtures)."""
    value = raw.get("read_dirs")
    if value is None:
        return ()
    items = as_list(value)
    if items is None or len(items) > READ_DIRS_MAX:
        raise Refused(f"read_dirs: expected a list of at most {READ_DIRS_MAX} paths")
    home_resolved = Path.home().resolve()
    out: list[str] = []
    seen: set[str] = set()
    for idx, entry in enumerate(items):
        if not isinstance(entry, str) or not entry.strip():
            raise Refused(f"read_dirs[{idx}]: must be a non-empty absolute directory path")
        raw_path = Path(entry.strip()).expanduser()
        if not raw_path.is_absolute() or not raw_path.is_dir():
            raise Refused(f"read_dirs[{idx}]: {entry!r} must be an existing absolute directory")
        resolved = raw_path.resolve()
        if resolved == Path("/") or resolved == home_resolved:
            raise Refused(f"read_dirs[{idx}]: refusing broad root {resolved}")
        for candidate in (str(raw_path), str(resolved)):
            if candidate not in seen:
                seen.add(candidate)
                out.append(candidate)
    return tuple(out)


def load_sheet(path: Path) -> Sheet:
    if not path.is_file() or path.stat().st_size > SHEET_BYTES_MAX:
        raise Refused(f"sheet {path} is missing or over {SHEET_BYTES_MAX} bytes")
    try:
        raw = as_object(json.loads(path.read_text()))
    except (json.JSONDecodeError, UnicodeDecodeError) as err:
        raise Refused(f"sheet {path} is not JSON: {err}") from err
    rows = None if raw is None else as_list(raw.get("rhinos"))
    if raw is None or rows is None:
        raise Refused("sheet needs a rhinos list")
    if not 1 <= len(rows) <= RHINOS_MAX:
        raise Refused(f"sheet has {len(rows)} rhinos; allowed 1-{RHINOS_MAX}")
    rhinos = [parse_rhino(row, index) for index, row in enumerate(rows)]
    names = [rhino.name for rhino in rhinos]
    if len(set(names)) != len(names):
        raise Refused("rhino names must be unique")
    owl_model = text_field(raw, "owl_model", "sheet")
    scaffolding = parse_scaffolding(raw, path.resolve().parent)
    read_dirs = parse_read_dirs(raw)
    sheet = Sheet(
        path.resolve(),
        rhinos,
        owl_model,
        cap_field(raw, "owl_cap_usd", "sheet"),
        scaffolding,
        read_dirs,
    )
    assert len(sheet.rhinos) <= RHINOS_MAX
    return sheet


# -- budget and model, through guard.py / agy_guard.py so there is one authority


def _load_module(name: str, path: Path) -> ModuleType:
    if not path.is_file():
        raise Refused(f"missing guard module at {path}")
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None, path
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module  # dataclasses look the module up while building classes
    loader.exec_module(module)
    return module


def load_guard() -> ModuleType:
    return _load_module("rom_guard", GUARD_PATH)


def load_agy_guard() -> ModuleType:
    return _load_module("rom_agy_guard", AGY_GUARD_PATH)


def resolve_model(model: str, harness: str) -> str:
    """Map cross-harness model aliases (Opus <-> Neon, Sonnet <-> Helium, Haiku <-> Hydrogen)."""
    assert harness in ("claude", "agy"), f"unexpected harness {harness!r}"
    cleaned = model.strip()
    key = cleaned.lower()
    if harness == "claude":
        return CLAUDE_MODEL_ALIASES.get(key, cleaned)
    return AGY_MODEL_ALIASES.get(key, cleaned)


def projects_dir() -> Path:
    return Path(os.environ.get("ROM_PROJECTS_DIR", str(Path.home() / ".claude" / "projects")))


def agy_brain_dirs() -> list[Path]:
    override = os.environ.get("ROM_AGY_BRAIN_DIR", "").strip()
    if override:
        return [Path(part) for part in override.split(os.pathsep) if part]
    home = Path.home()
    return [
        home / ".gemini" / "antigravity" / "brain",
        home / ".gemini" / "antigravity-cli" / "brain",
    ]


def find_agy_transcripts(session: str) -> list[Path]:
    if not SESSION_PATTERN.fullmatch(session):
        raise Refused(f"session id {session!r} is malformed")
    found: list[Path] = []
    seen: set[Path] = set()
    for brain_dir in agy_brain_dirs():
        candidate = brain_dir / session / ".system_generated" / "logs" / "transcript.jsonl"
        if candidate.is_file():
            resolved = candidate.resolve()
            if resolved not in seen:
                seen.add(resolved)
                found.append(candidate)
    return found


def main_transcript(session: str) -> Path:
    if not SESSION_PATTERN.fullmatch(session):
        raise Refused(f"session id {session!r} is malformed")
    matches = sorted(projects_dir().glob(f"*/{session}.jsonl"))
    if len(matches) != 1:
        raise Refused(f"found {len(matches)} transcripts for session {session}; need exactly 1")
    return matches[0]


def resolve_session(session: str, harness: str) -> tuple[str, Path]:
    """Resolve (harness, main transcript path), failing closed on missing or ambiguous IDs."""
    if harness not in HARNESSES:
        raise Refused(f"unknown harness {harness!r}; expected one of {HARNESSES}")
    if harness == "claude":
        return "claude", main_transcript(session)
    if harness == "agy":
        agy_matches = find_agy_transcripts(session)
        if len(agy_matches) != 1:
            raise Refused(
                f"found {len(agy_matches)} Antigravity transcripts for session {session};"
                " need exactly 1"
            )
        return "agy", agy_matches[0]
    claude_path: Path | None = None
    try:
        claude_path = main_transcript(session)
    except Refused:
        claude_path = None
    agy_matches = find_agy_transcripts(session)
    if claude_path is not None and not agy_matches:
        return "claude", claude_path
    if claude_path is None and len(agy_matches) == 1:
        return "agy", agy_matches[0]
    if claude_path is not None and agy_matches:
        raise Refused(
            f"session {session} matched both Claude and Antigravity; pass --harness claude|agy"
        )
    raise Refused(
        f"found 0 Claude and {len(agy_matches)} Antigravity transcripts for session {session};"
        " need exactly 1"
    )


def check_budget(main_path: Path, models: list[str], total_usd: float) -> str:
    guard = load_guard()
    prices = guard.load_prices(guard.PRICES_PATH)
    try:
        for raw_model in models:
            model = resolve_model(raw_model, "claude")
            guard.check_ceiling(model, guard.rates_for_launch(model, prices).rates, prices)
        budget = guard.budget_line(main_path)
    except guard.Refusal as err:
        raise Refused(str(err)) from err
    if budget.off:
        return f"budget off; this launch caps at ${total_usd:.2f}"
    if budget.dollars is None or budget.since is None:
        raise Refused("no budget line or approved proposal; propose one first")
    spend = guard.spend_usd(guard.subagent_files(main_path), budget.since, prices)
    left_usd = budget.dollars - spend.dollars
    if total_usd > left_usd:
        raise Refused(f"caps total ${total_usd:.2f}, budget has ${left_usd:.2f} left")
    return f"caps total ${total_usd:.2f} of ${left_usd:.2f} left"


def agy_rhinos_dir(main_path: Path) -> Path:
    return main_path.parent.parent.parent / "rhinos"


def _agy_transcript_claude_spend(path: Path, agy_guard: ModuleType, prices: object) -> float:
    spend = 0.0
    for rec in agy_guard.iter_jsonl(path, agy_guard.SUBAGENT_BYTES_MAX):
        if rec.get("type") != "PLANNER_RESPONSE":
            continue
        model = rec.get("model")
        if not isinstance(model, str):
            continue
        rates = agy_guard.claude_rates_for(model, prices)
        if rates is not None:
            spend += (
                agy_guard.nonneg_int(rec.get("input_tokens")) * rates["in"]
                + agy_guard.nonneg_int(rec.get("cache_read_tokens")) * rates["cr"]
                + agy_guard.nonneg_int(rec.get("output_tokens")) * rates["out"]
            ) / agy_guard.TOKENS_PER_MILLION
    return spend


def check_agy_model_ceiling(raw_model: str, agy_guard: ModuleType, prices: object) -> str:
    """Resolve and validate one Antigravity model against the Opus/Neon ceiling."""
    resolved = resolve_model(raw_model, "agy")
    if resolved.lower().startswith(AGY_GEMINI_PREFIXES):
        return resolved
    try:
        rates = agy_guard.claude_rates_for(resolved, prices)
        if rates is not None:
            agy_guard.check_ceiling(resolved, rates, prices)
            return resolved
    except agy_guard.Refusal as err:
        raise Refused(str(err)) from err
    raise Refused(
        f"unknown Antigravity model {raw_model!r} (resolved {resolved!r});"
        " use neon/helium/opus/sonnet or an exact `agy models` id"
    )


def check_budget_agy(main_path: Path, models: list[str], total_usd: float) -> str:
    agy_guard = load_agy_guard()
    try:
        prices = agy_guard.load_prices(agy_guard.PRICES_PATH)
        for raw_model in models:
            check_agy_model_ceiling(raw_model, agy_guard, prices)
        summary = agy_guard.scan_main_transcript(main_path)
        _, sub_spend = agy_guard.scan_subagents(main_path, prices)
        rhino_dir = agy_rhinos_dir(main_path)
        prior_rhino_spend = 0.0
        if rhino_dir.is_dir():
            for log_file in sorted(rhino_dir.glob("rhino-*.jsonl"))[: agy_guard.SUBAGENT_FILES_MAX]:
                prior_rhino_spend += _agy_transcript_claude_spend(log_file, agy_guard, prices)
    except agy_guard.Refusal as err:
        raise Refused(str(err)) from err
    if summary.budget_off:
        return f"agy budget off; this launch caps at ${total_usd:.2f}"
    if summary.budget_dollars is None:
        raise Refused("no budget line or approved proposal; propose one first")
    left_usd = summary.budget_dollars - (sub_spend + prior_rhino_spend)
    if total_usd > left_usd:
        raise Refused(f"caps total ${total_usd:.2f}, budget has ${left_usd:.2f} left")
    return f"agy caps total ${total_usd:.2f} of ${left_usd:.2f} left"


def check_budget_for_harness(
    harness: str, main_path: Path, models: list[str], total_usd: float
) -> str:
    if harness == "agy":
        return check_budget_agy(main_path, models, total_usd)
    return check_budget(main_path, models, total_usd)


# -- running one headless session


def repo_root(start: Path) -> Path:
    out = subprocess.run(
        ["git", "-C", str(start), "rev-parse", "--show-toplevel"],
        capture_output=True,
        text=True,
        timeout=GIT_TIMEOUT_S,
        check=False,
    )
    if out.returncode != 0:
        raise Refused(f"{start} is not inside a git repo")
    return Path(out.stdout.strip())


def claude_command(
    model: str,
    cap_usd: float,
    worktree: str | None,
    prompt: str,
    scaffolding: Scaffolding = NO_SCAFFOLDING,
    *,
    denied_tools: str = DENIED_TOOLS,
) -> list[str]:
    sources = ",".join(scaffolding.setting_sources)  # "" loads nothing: the cheap default
    resolved_model = resolve_model(model, "claude")
    # the prompt goes right after -p: --mcp-config eats trailing values up to the next
    # flag, so with a trailing prompt it swallowed the whole Owl brief (2026-11-28)
    command = [
        os.environ.get("ROM_CLAUDE_BIN", "claude"),
        "-p",
        prompt,
        "--model",
        resolved_model,
        "--max-budget-usd",
        f"{cap_usd:.2f}",
        "--output-format",
        "json",
        "--permission-mode",
        "acceptEdits",
        "--allowedTools",
        ALLOWED_TOOLS,
        "--disallowedTools",
        denied_tools,
        "--settings",
        json.dumps(SANDBOX),
        "--setting-sources",
        sources,
        *MCP_OFF,
    ]
    if scaffolding.rules_text:
        command += ["--append-system-prompt", scaffolding.rules_text]
    if worktree is not None:
        command += ["-w", worktree]
    return command


def agy_allow_rules(read_dirs: tuple[str, ...] = ()) -> list[str]:
    """Allow read_file on temp roots (matching --sandbox) plus explicit sheet read_dirs."""
    candidates: list[str] = ["/tmp", tempfile.gettempdir()]
    resolved_extras: list[str] = []
    for raw in (*candidates, *read_dirs):
        p = Path(raw)
        resolved_extras.append(str(p))
        try:
            resolved_extras.append(str(p.resolve()))
        except OSError:
            pass
    rules: list[str] = []
    seen: set[str] = set()
    for item in resolved_extras:
        if item and item not in seen:
            seen.add(item)
            rules.append(f"read_file({item})")
    return rules


def agy_settings(
    denied_rules: tuple[str, ...], read_dirs: tuple[str, ...] = ()
) -> dict[str, object]:
    return {
        "enableTerminalSandbox": True,
        "toolPermission": "proceed-in-sandbox",
        "permissions": {
            "allow": agy_allow_rules(read_dirs),
            "deny": list(denied_rules),
        },
    }


def agy_command(
    model: str,
    prompt: str,
    scaffolding: Scaffolding = NO_SCAFFOLDING,
    *,
    denied_rules: tuple[str, ...] = AGY_DENIED_RULES,
    read_dirs: tuple[str, ...] = (),
) -> list[str]:
    resolved_model = resolve_model(model, "agy")
    full_prompt = f"{scaffolding.rules_text}\n\n{prompt}" if scaffolding.rules_text else prompt
    return [
        os.environ.get("ROM_AGY_BIN", "agy"),
        "-p",
        full_prompt,
        "--model",
        resolved_model,
        "--mode",
        "accept-edits",
        "--sandbox",
        "--no-server",
        "--disable-slash-commands",
        "--output-format",
        "json",
        "--print-timeout",
        f"{RUN_TIMEOUT_S}s",
        "--settings",
        json.dumps(agy_settings(denied_rules, read_dirs), separators=(",", ":")),
    ]


def ensure_agy_worktree(root: Path, rhino_name: str) -> Path:
    """Create the isolated git worktree at .claude/worktrees/rom-<name> for an agy rhino."""
    worktree = root / ".claude" / "worktrees" / f"rom-{rhino_name}"
    branch = f"worktree-rom-{rhino_name}"
    assert not worktree.exists(), f"worktree already exists: {worktree}"
    worktree.parent.mkdir(parents=True, exist_ok=True)
    out = subprocess.run(
        ["git", "-C", str(root), "worktree", "add", "-b", branch, str(worktree), "HEAD"],
        capture_output=True,
        text=True,
        timeout=GIT_TIMEOUT_S,
        check=False,
    )
    if out.returncode != 0:
        raise Refused(f"git worktree add failed for {rhino_name}: {out.stderr.strip()}")
    assert worktree.is_dir(), f"worktree missing after git worktree add: {worktree}"
    return worktree


def write_text_atomic(path: Path, text: str) -> None:
    """Write text to a sibling temp file and atomically replace path."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
        os.replace(tmp_path, path)
    except BaseException:
        if tmp_path.exists():
            tmp_path.unlink()
        raise


def write_json_atomic(path: Path, payload: dict[str, object]) -> None:
    write_text_atomic(path, json.dumps(payload, indent=2) + "\n")


def git_head(root: Path) -> str | None:
    out = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        timeout=GIT_TIMEOUT_S,
        check=False,
    )
    return out.stdout.strip() if out.returncode == 0 and out.stdout.strip() else None


def dirty_tracked_files(root: Path) -> list[str]:
    """Tracked uncommitted edits that will be invisible to HEAD-branched worktrees."""
    out = subprocess.run(
        ["git", "-C", str(root), "status", "--porcelain"],
        capture_output=True,
        text=True,
        timeout=GIT_TIMEOUT_S,
        check=False,
    )
    if out.returncode != 0:
        return []
    return [line for line in out.stdout.splitlines() if line and not line.startswith("??")]


def partial_path(sheet: Sheet, rhino_name: str) -> Path:
    return sheet.path.parent / f".{sheet.path.stem}.{rhino_name}.partial.json"


def stamp_proposed_ledger(
    ledger_path: Path,
    sheet_stem: str,
    status: str,
    *,
    ttl_hours: int = PROPOSED_TTL_HOURS,
    now: datetime.datetime | None = None,
) -> bool:
    """Stamp or refresh the UTC expires_at batch header on proposed-ledger.md after Owl exits."""
    if not ledger_path.is_file():
        return False
    base = now if now is not None else datetime.datetime.now(datetime.timezone.utc)
    expires = (base + datetime.timedelta(hours=ttl_hours)).strftime("%Y-%m-%dT%H:%M:%SZ")
    header = f"<!-- rhino-owl batch: {sheet_stem} | status: {status} | expires_at: {expires} -->"
    pattern = re.compile(rf"^<!-- rhino-owl batch: {re.escape(sheet_stem)} \| .* -->$", re.M)
    existing = ledger_path.read_text(encoding="utf-8")
    if pattern.search(existing) is not None:
        updated = pattern.sub(header, existing, count=1)
    else:
        updated = f"{header}\n\n{existing.lstrip()}"
    write_text_atomic(ledger_path, updated)
    return True


def push_fenced_env() -> dict[str, str]:
    """The environment with every remote's push URL rewritten to a dead host. The deny list
    matches `git push` by its prefix, so `git -C dir push` would slip past it; this doesn't."""
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_CONFIG_")}
    env.update(GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0=PUSH_FENCE_KEY, GIT_CONFIG_VALUE_0="")
    return env


def explicit_push_urls(root: Path) -> str:
    """Any remote.*.pushurl lines; git never rewrites those, so the fence can't cover them."""
    out = subprocess.run(
        ["git", "-C", str(root), "config", "--get-regexp", r"^remote\..*\.pushurl$"],
        capture_output=True,
        text=True,
        check=False,
    )
    if out.returncode not in (0, 1):  # 1 is "no match"; anything else, fail closed
        raise Refused(f"git config failed in {root}: {out.stderr.strip()}")
    return out.stdout.strip()


def run_session(command: list[str], cwd: Path) -> dict[str, object]:
    """Run one claude -p; 'status' is set only when the run itself says capped or crashed."""
    try:
        out = subprocess.run(
            command,
            cwd=cwd,
            env=push_fenced_env(),
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            timeout=RUN_TIMEOUT_S,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return {"exit": None, "subtype": "timeout", "status": "crashed"}
    result: dict[str, object] = {"exit": out.returncode}
    lines = out.stdout.strip().splitlines()
    try:
        parsed = as_object(json.loads(lines[-1])) if lines else None
    except json.JSONDecodeError:
        parsed = None
    if parsed is None:
        result.update(subtype="no-json", status="crashed", stderr=out.stderr[-2000:])
        return result
    result.update(
        subtype=parsed.get("subtype"),
        cost_usd=parsed.get("total_cost_usd"),
        session=parsed.get("session_id"),
    )
    if parsed.get("subtype") == CAPPED_SUBTYPE:
        result["status"] = "capped"
    elif out.returncode != 0 or parsed.get("is_error"):
        result["status"] = "crashed"
    return result


def _parse_last_json_object(stdout: str) -> dict[str, object] | None:
    """Scan backwards for the last JSON object line (tolerates leading CLI spinner output)."""
    for line in reversed(stdout.splitlines()):
        stripped = line.strip()
        if not stripped.startswith("{"):
            continue
        try:
            parsed = as_object(json.loads(stripped))
        except json.JSONDecodeError:
            continue
        if parsed is not None:
            return parsed
    return None


def _agy_usage_cost_usd(resolved_model: str, usage: dict[str, object] | None) -> float:
    if usage is None or not resolved_model.lower().startswith("claude-"):
        return 0.0
    try:
        agy_guard = load_agy_guard()
        prices = agy_guard.load_prices(agy_guard.PRICES_PATH)
        rates = agy_guard.claude_rates_for(resolved_model, prices)
    except (Refused, Exception):  # noqa: BLE001 -- cost display only; budget check already ran
        return 0.0
    if rates is None:
        return 0.0
    return round(
        (
            agy_guard.nonneg_int(usage.get("input_tokens")) * rates["in"]
            + agy_guard.nonneg_int(usage.get("cache_read_tokens")) * rates["cr"]
            + agy_guard.nonneg_int(usage.get("output_tokens")) * rates["out"]
        )
        / agy_guard.TOKENS_PER_MILLION,
        6,
    )


def run_agy_session(command: list[str], cwd: Path, resolved_model: str) -> dict[str, object]:
    """Run one agy -p; 'status' is set only when the run itself says crashed."""
    try:
        out = subprocess.run(
            command,
            cwd=cwd,
            env=push_fenced_env(),
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            timeout=RUN_TIMEOUT_S,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return {"exit": None, "subtype": "timeout", "status": "crashed", "model": resolved_model}
    result: dict[str, object] = {"exit": out.returncode, "model": resolved_model}
    parsed = _parse_last_json_object(out.stdout)
    if parsed is None:
        result.update(subtype="no-json", status="crashed", stderr=out.stderr[-2000:])
        return result
    raw_status = parsed.get("status")
    usage = as_object(parsed.get("usage"))
    result.update(
        subtype=raw_status.lower() if isinstance(raw_status, str) else None,
        cost_usd=_agy_usage_cost_usd(resolved_model, usage),
        session=parsed.get("conversation_id"),
    )
    if usage is not None:
        result["usage"] = usage
    if out.returncode != 0 or raw_status != "SUCCESS":
        result["status"] = "crashed"
    return result


def copy_transcript(main_path: Path, session: object) -> str | None:
    """Copy a finished Claude run's transcript where guard.py counts it; None if missing."""
    if not isinstance(session, str) or not SESSION_PATTERN.fullmatch(session):
        return None
    found = [path for path in projects_dir().glob(f"*/{session}.jsonl") if path != main_path]
    if len(found) != 1:
        return None
    target = main_path.with_suffix("") / "rhinos" / f"rhino-{session}.jsonl"
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(found[0], target)
    assert target.is_file(), target
    return str(found[0])


def copy_agy_transcript(main_path: Path, session: object) -> str | None:
    """Copy a finished agy run's transcript beside the Antigravity session; None if missing."""
    if not isinstance(session, str) or not SESSION_PATTERN.fullmatch(session):
        return None
    main_resolved = main_path.resolve()
    found = [path for path in find_agy_transcripts(session) if path.resolve() != main_resolved]
    if len(found) != 1:
        return None
    target = agy_rhinos_dir(main_path) / f"rhino-{session}.jsonl"
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(found[0], target)
    assert target.is_file(), target
    return str(found[0])


def extract_agy_permission_error(transcript: object) -> str | None:
    """Return the first permission-denial error snippet from an agy transcript, else None."""
    if not isinstance(transcript, str) or not transcript:
        return None
    path = Path(transcript)
    if not path.is_file():
        return None
    try:
        with path.open("rb") as handle:
            raw = handle.read(AGY_TRANSCRIPT_SCAN_BYTES_MAX)
    except OSError:
        return None
    for line in raw.decode("utf-8", errors="replace").splitlines():
        lowered = line.lower()
        if not any(pat in lowered for pat in AGY_PERM_DENY_PATTERNS):
            continue
        try:
            rec = as_object(json.loads(line))
        except json.JSONDecodeError:
            rec = None
        text = rec.get("content") if rec is not None else None
        if isinstance(text, str) and text.strip():
            for subline in text.splitlines():
                if any(pat in subline.lower() for pat in AGY_PERM_DENY_PATTERNS):
                    return subline.strip()[:240]
            return text.strip().splitlines()[0][:240]
        return line.strip()[:240]
    return None


def copy_transcript_for_harness(harness: str, main_path: Path, session: object) -> str | None:
    if harness == "agy":
        return copy_agy_transcript(main_path, session)
    return copy_transcript(main_path, session)


# -- rhinos


def rhino_prompt(rhino: Rhino, user_present: bool) -> str:
    device = (
        f"\nDevice: {rhino.device}. The user is present. Only commands that don't change its"
        " lasting state: no settings, SELinux or reboot changes, and remove nothing that"
        " isn't your own app."
        if rhino.device
        else ""
    )
    assert not rhino.device or user_present
    return (
        "You are a rhino in a Rhino-Owl exploration. Build fast. Don't plan or write docs beyond"
        " the log below. Your code will be deleted; only what you observe matters, and failures"
        " count as much as successes.\n"
        f"Question: {rhino.question}\nYour direction: {rhino.direction}\n"
        f"It differs from the other rhinos on: {rhino.axis}\n"
        "Implement your assigned direction faithfully to the stop point; do not substitute a"
        " different approach even if this direction hits friction.\n"
        f"Stop point: {rhino.stop_point}. Stop there; don't polish.{device}\n"
        "Log: append to rhino.log in the current directory as you go: what you tried, every"
        " command you ran with its literal output and exit code (for runtime/execution claims),"
        " and every outside source you read (URL or path). When you stop by choice, the last line"
        " is 'STATUS: done', or 'STATUS: waiting-human' if a person must look at or do something"
        " physical; then first append the request (what to do, what to report) to human-queue.md.\n"
        "Stay inside the current directory. Do not spawn subagents."
        " If any command or tool call is denied or fails permanently, record the exact error in"
        " rhino.log before exiting."
        " No sudo, git push, defaults write or system settings."
    )


def logged_status(log: Path) -> str:
    last = log.read_text().strip().splitlines()[-1:] if log.is_file() else []
    if last and last[0] in ("STATUS: done", "STATUS: waiting-human"):
        return last[0][len("STATUS: ") :]
    return "unknown"


def finish_rhino(
    root: Path,
    main_path: Path,
    rhino: Rhino,
    result: dict[str, object],
    *,
    base_sha: str | None = None,
    harness: str = "claude",
) -> dict[str, object]:
    worktree = root / ".claude" / "worktrees" / f"rom-{rhino.name}"
    log = worktree / "rhino.log"
    if "status" in result and worktree.is_dir():
        with log.open("a") as handle:  # a capped or crashed rhino can't write its own status
            handle.write(f"STATUS: {result['status']}\n")
    if "status" not in result:
        result["status"] = logged_status(log)
    copied_transcript = copy_transcript_for_harness(harness, main_path, result.get("session"))
    result.update(
        name=rhino.name,
        label=rhino.label,
        base_sha=base_sha,
        worktree=str(worktree),
        log=str(log),
        transcript=copied_transcript,
    )
    if harness == "agy" and result["status"] == "unknown":
        perm_err = extract_agy_permission_error(copied_transcript)
        if perm_err is not None:
            result["permission_error"] = perm_err
    assert result["status"] in ("done", "waiting-human", "capped", "crashed", "unknown")
    return result


def run_group(
    root: Path,
    main_path: Path,
    sheet: Sheet,
    group: list[Rhino],
    user_present: bool,
    harness: str = "claude",
) -> list[dict[str, object]]:
    results: list[dict[str, object]] = []
    for rhino in group:  # one device, one rhino at a time
        # capture HEAD immediately before each rhino spawns (serial groups run hours apart)
        base_sha = git_head(root)
        prompt = rhino_prompt(rhino, user_present)
        if harness == "agy":
            worktree = ensure_agy_worktree(root, rhino.name)
            resolved_model = resolve_model(rhino.model, "agy")
            command = agy_command(rhino.model, prompt, sheet.scaffolding, read_dirs=sheet.read_dirs)
            raw_result = run_agy_session(command, worktree, resolved_model)
        else:
            command = claude_command(
                rhino.model,
                rhino.cap_usd,
                f"rom-{rhino.name}",
                prompt,
                sheet.scaffolding,
            )
            raw_result = run_session(command, root)
        finished = finish_rhino(
            root,
            main_path,
            rhino,
            raw_result,
            base_sha=base_sha,
            harness=harness,
        )
        write_json_atomic(partial_path(sheet, rhino.name), finished)
        results.append(finished)
    return results


def groups_of(rhinos: list[Rhino]) -> list[list[Rhino]]:
    by_device: dict[str, list[Rhino]] = {}
    alone: list[list[Rhino]] = []
    for rhino in rhinos:
        if rhino.device is None:
            alone.append([rhino])
        else:
            by_device.setdefault(rhino.device, []).append(rhino)
    groups = alone + list(by_device.values())
    assert sum(len(group) for group in groups) == len(rhinos)
    return groups


def scaffolding_notice(scaffolding: Scaffolding) -> str:
    sources = ",".join(scaffolding.setting_sources) or "none"
    size = len(scaffolding.rules_text.encode())
    return (
        f"rhino: NOTICE scaffolding on (setting sources: {sources}; "
        f"{len(scaffolding.rule_files)} rule files, {size} bytes). Rhinos are meant to start "
        "bare, which is what keeps them cheap. Every rhino now pays for this at startup, out "
        "of its own cap; a rhino whose cap goes mostly on startup stops before it builds much. "
        "Raise cap_usd to make up for it."
    )


def launch(sheet: Sheet, session: str, user_present: bool, harness: str = "auto") -> int:
    if any(rhino.device for rhino in sheet.rhinos) and not user_present:
        raise Refused("a rhino needs a device; hardware rhinos run only with --user-present")
    root = repo_root(sheet.path.parent)
    push_urls = explicit_push_urls(root)
    if push_urls:
        raise Refused(
            f"a remote sets its own pushurl, which the push fence can't rewrite: {push_urls}"
        )
    for rhino in sheet.rhinos:
        if (root / ".claude" / "worktrees" / f"rom-{rhino.name}").exists():
            raise Refused(f"worktree rom-{rhino.name} already exists; remove it or rename")
    active_harness, main_path = resolve_session(session, harness)
    total_usd = sum(rhino.cap_usd for rhino in sheet.rhinos) + sheet.owl_cap_usd
    models = [rhino.model for rhino in sheet.rhinos] + [sheet.owl_model]
    print(f"rhino: {check_budget_for_harness(active_harness, main_path, models, total_usd)}")
    dirty = dirty_tracked_files(root)
    if dirty:
        print(
            f"rhino: NOTICE {len(dirty)} tracked file(s) have uncommitted edits;"
            " worktrees branch from committed HEAD and will not see them.",
            file=sys.stderr,
        )
    if sheet.scaffolding != NO_SCAFFOLDING:
        print(scaffolding_notice(sheet.scaffolding), file=sys.stderr)
    results: list[dict[str, object]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=RHINOS_MAX) as pool:
        futures = [
            pool.submit(run_group, root, main_path, sheet, group, user_present, active_harness)
            for group in groups_of(sheet.rhinos)
        ]
        for future in futures:
            results.extend(future.result())
    assert len(results) == len(sheet.rhinos)
    results_path = sheet.path.with_suffix(".results.json")
    distinct_shas = sorted({str(r["base_sha"]) for r in results if r.get("base_sha")})
    recorded: dict[str, object] = {
        "complete": True,
        "harness": active_harness,
        "rhinos": results,
    }
    if len(distinct_shas) > 1:
        recorded["base_sha_mismatch"] = True
        print(
            f"rhino: NOTICE rhinos branched from different HEADs: {', '.join(distinct_shas)}",
            file=sys.stderr,
        )
    if sheet.scaffolding != NO_SCAFFOLDING:  # the Owl should know the rhinos didn't start bare
        recorded["scaffolding"] = {
            "setting_sources": list(sheet.scaffolding.setting_sources),
            "rule_files": list(sheet.scaffolding.rule_files),
        }
    write_json_atomic(results_path, recorded)
    for rhino in sheet.rhinos:
        part = partial_path(sheet, rhino.name)
        if part.exists():
            part.unlink()
    for result in results:
        print(f"rhino: {result['name']} {result['status']} ${result.get('cost_usd')}")
        if result.get("permission_error"):
            print(
                f"rhino: NOTICE {result['name']} hit permission denial:"
                f" {result['permission_error']}",
                file=sys.stderr,
            )
        elif result["status"] == "unknown" and not Path(str(result["log"])).is_file():
            print(
                f"rhino: NOTICE {result['name']} exited unknown with no rhino.log",
                file=sys.stderr,
            )
    print(f"rhino: results in {results_path}")
    uncounted = [result["name"] for result in results if result["transcript"] is None]
    if uncounted:
        print(
            f"rhino: transcripts not found for {uncounted}; their spend is NOT counted by guard",
            file=sys.stderr,
        )
    crashed = any(result["status"] == "crashed" for result in results)
    return 1 if crashed or uncounted else 0


# -- the Owl


def validate_results_complete(sheet: Sheet, recorded: dict[str, object]) -> None:
    """Refuse owl() unless every rhino in sheet finished and results were written cleanly."""
    if recorded.get("complete") is False:
        raise Refused("rhino results are marked incomplete; finish launch before running owl")
    rows = as_list(recorded.get("rhinos"))
    if rows is None:
        raise Refused("rhino results file has no rhinos list")
    expected = {rhino.name for rhino in sheet.rhinos}
    found: set[str] = set()
    for row in rows:
        item = as_object(row)
        if item is not None and isinstance(item.get("name"), str):
            found.add(str(item["name"]))
    if len(rows) != len(sheet.rhinos) or found != expected:
        raise Refused(
            f"rhino results incomplete: expected {sorted(expected)}, found {sorted(found)}"
        )


def owl(sheet: Sheet, session: str, user_present: bool, harness: str = "auto") -> int:
    if any(rhino.device for rhino in sheet.rhinos) and not user_present:
        raise Refused("the Owl re-runs hardware rhinos; run it only with --user-present")
    results_path = sheet.path.with_suffix(".results.json")
    if not results_path.is_file():
        raise Refused(f"no rhino results at {results_path}; launch first")
    recorded = as_object(json.loads(results_path.read_text()))
    if recorded is None:
        raise Refused(f"rhino results at {results_path} is not a JSON object")
    validate_results_complete(sheet, recorded)
    if not OWL_BRIEF_PATH.is_file():
        raise Refused(f"missing Owl brief at {OWL_BRIEF_PATH}; re-sync rhino-owl plugin")
    root = repo_root(sheet.path.parent)
    push_urls = explicit_push_urls(root)
    if push_urls:
        raise Refused(
            f"a remote sets its own pushurl, which the push fence can't rewrite: {push_urls}"
        )
    active_harness, main_path = resolve_session(session, harness)
    budget_msg = check_budget_for_harness(
        active_harness, main_path, [sheet.owl_model], sheet.owl_cap_usd
    )
    print(f"rhino: owl {budget_msg}")
    ledger_path = sheet.path.parent / "proposed-ledger.md"
    prompt = (
        OWL_BRIEF_PATH.read_text() + f"\n\nLaunch sheet: {sheet.path}\n"
        f"Rhino results: {results_path}\nEvidence folder: {evidence_dir(sheet)}\n"
        f"Ledger rows go to: {ledger_path}\n"
    )
    if active_harness == "agy":
        resolved_model = resolve_model(sheet.owl_model, "agy")
        command = agy_command(
            sheet.owl_model,
            prompt,
            denied_rules=AGY_OWL_DENIED_RULES,
            read_dirs=sheet.read_dirs,
        )
        result = run_agy_session(command, root, resolved_model)
    else:
        result = run_session(
            claude_command(
                sheet.owl_model,
                sheet.owl_cap_usd,
                None,
                prompt,
                denied_tools=OWL_DENIED_TOOLS,
            ),
            root,
        )
    result.setdefault("status", "done")
    result["transcript"] = copy_transcript_for_harness(
        active_harness, main_path, result.get("session")
    )
    stamp_proposed_ledger(ledger_path, sheet.path.stem, str(result["status"]))
    recorded["owl"] = result
    write_json_atomic(results_path, recorded)
    print(f"rhino: owl {result['status']} ${result.get('cost_usd')}")
    if result["transcript"] is None:
        print("rhino: owl transcript not found; its spend is NOT counted by guard", file=sys.stderr)
    return 0 if result["status"] == "done" and result["transcript"] is not None else 1


# -- cleanup, after the user accepts the rows


def git(root: Path, *args: str) -> bool:
    out = subprocess.run(
        ["git", "-C", str(root), *args],
        capture_output=True,
        text=True,
        timeout=GIT_TIMEOUT_S,
        check=False,
    )
    if out.returncode != 0:
        print(f"rhino: git {' '.join(args)} failed: {out.stderr.strip()}", file=sys.stderr)
    return out.returncode == 0


def evidence_dir(sheet: Sheet) -> Path:
    return sheet.path.parent / "rom-evidence" / sheet.path.stem


def remove(sheet: Sheet) -> int:
    # one-way door: refuse unless the Owl finished and left evidence behind
    results_path = sheet.path.with_suffix(".results.json")
    results = as_object(json.loads(results_path.read_text())) if results_path.is_file() else None
    owl_result = None if results is None else as_object(results.get("owl"))
    if owl_result is None or owl_result.get("status") != "done":
        raise Refused("the Owl has not finished (status done) for this sheet; nothing removed")
    if not evidence_dir(sheet).is_dir():
        raise Refused(f"no evidence folder at {evidence_dir(sheet)}; nothing removed")
    root = repo_root(sheet.path.parent)
    ok = True
    for rhino in sheet.rhinos:
        worktree = root / ".claude" / "worktrees" / f"rom-{rhino.name}"
        if worktree.parent.parent.parent != root:  # an explicit check: asserts vanish under -O
            raise Refused(f"worktree path {worktree} is outside {root}; nothing removed")
        if worktree.exists():  # -w leaves it locked, so force twice
            ok = git(root, "worktree", "remove", "--force", "--force", str(worktree)) and ok
        ok = git(root, "branch", "-D", f"worktree-rom-{rhino.name}") and ok
        print(f"rhino: removed {worktree}" if not worktree.exists() else f"rhino: kept {worktree}")
    return 0 if ok else 1


# -- entry

USAGE = (
    "usage: rhino.py launch|owl --sheet PATH --session ID"
    " [--harness auto|claude|agy] [--user-present]\n"
    "       rhino.py remove --sheet PATH"
)


def parse_args(argv: list[str]) -> dict[str, str]:
    if not argv or argv[0] not in ("launch", "owl", "remove"):
        raise Refused(USAGE)
    values: dict[str, str] = {"command": argv[0]}
    rest = list(argv[1:])
    while rest:  # each pass consumes at least one item
        flag = rest.pop(0)
        if flag == "--user-present":
            values["user-present"] = "yes"
        elif flag in ("--sheet", "--session", "--harness") and rest and flag[2:] not in values:
            values[flag[2:]] = rest.pop(0)
        else:
            raise Refused(f"bad argument {flag}\n{USAGE}")
    harness = values.setdefault("harness", "auto")
    if harness not in HARNESSES:
        raise Refused(f"bad --harness {harness!r}; expected one of {HARNESSES}\n{USAGE}")
    needed = ["sheet"] + (["session"] if values["command"] != "remove" else [])
    missing = [name for name in needed if name not in values]
    if missing:
        raise Refused(f"missing --{', --'.join(missing)}\n{USAGE}")
    return values


def main(argv: list[str]) -> int:
    try:
        args = parse_args(argv)
        sheet = load_sheet(Path(args["sheet"]))
        present = "user-present" in args
        if args["command"] == "launch":
            return launch(sheet, args["session"], present, harness=args["harness"])
        if args["command"] == "owl":
            return owl(sheet, args["session"], present, harness=args["harness"])
        return remove(sheet)
    except Refused as err:
        print(f"rhino: refused: {err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
