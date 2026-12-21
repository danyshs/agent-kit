"""Antigravity reader: lists sessions under ~/.gemini/antigravity/brain and turns one into
SessionData.

Raw text is read here and nowhere else. `content`, `thinking`, `error`, and tool arguments are
hashed or dropped; nothing free-text survives into SessionData. Attached subagents from
`.system_generated/subagents/*.json` fold into their parent as depth-1 turns.
"""

from __future__ import annotations

import json
import os
from dataclasses import dataclass, field, replace
from itertools import islice
from pathlib import Path

from traj.common import (
    SESSION_ID_RE,
    args_hash,
    as_dict,
    as_list,
    as_str,
    clean_name,
    is_eval_traffic,
    pair_antigravity_calls,
    parse_iso_ms,
    read_events,
    short_hash,
    unwrap_arg,
)
from traj.limits import (
    ANTIGRAVITY_IGNORED_TYPES,
    ANTIGRAVITY_MALFORMED_MAX_PERCENT,
    BLOCKS_PER_MESSAGE_MAX,
    CLAUDE_HEAD_BYTES_MAX,
    CLAUDE_HEAD_LINES_MAX,
    OTHER,
    READER_VERSION,
    RULE_VERSION,
    SCHEMA_VERSION,
    SESSIONS_MAX,
    SKIP_REASONS,
    STEPS_PER_SESSION_MAX,
    STORE_ENTRIES_MAX,
    SUB_FILES_MAX,
    TOOL_CLASS,
)
from traj.schema import (
    DAY_RE,
    SessionData,
    SessionRecord,
    SessionRef,
    Skip,
    StepRecord,
    TurnRecord,
)

_, UNREADABLE, _, _, EVAL, _, UNKNOWN_FORMAT, OVER_BOUND = SKIP_REASONS
EVAL_ROOT_NAMES = ("/tmp",)
DIR_ARG_KEYS = ("Cwd", "DirectoryPath", "SearchPath")
FILE_ARG_KEYS = ("Path", "AbsolutePath", "TargetFile", "file_path", "path")
DAY_LENGTH = 10
START_KEY = "start"


def _list_bounded(directory: Path, cap: int) -> list[Path] | str:
    assert cap > 0, "the cap is positive"
    try:
        children = list(islice(directory.iterdir(), cap + 1))
    except OSError as err:
        return f"cannot list {directory.name}: {err.strerror}"
    if len(children) > cap:
        return f"{directory.name} has more than {cap} entries"
    return sorted(children)


def _sources(paths: list[Path]) -> tuple[int, int] | None:
    total, newest = 0, 0
    for path in paths:
        try:
            stat = path.stat()
        except OSError:
            return None
        total += stat.st_size
        newest = max(newest, stat.st_mtime_ns // 1_000_000)
    return total, newest


def _is_ignored_workspace_path(raw: str) -> bool:
    if not raw.startswith("/"):
        return True
    parts = Path(raw).parts
    if ".gemini" in parts:
        return True
    return raw == "/tmp" or raw.startswith("/tmp/") or raw.startswith("/private/tmp/")


def _derive_workspace_root(dir_candidates: list[str], file_candidates: list[str]) -> str:
    """Pure path-only workspace root (zero live-disk stat calls)."""
    for d in dir_candidates:
        if not _is_ignored_workspace_path(d):
            return d
    parents = [str(Path(p).parent) for p in file_candidates if not _is_ignored_workspace_path(p)]
    if not parents:
        return ""
    if len(parents) == 1:
        return parents[0]
    try:
        common = os.path.commonpath(parents)
    except ValueError:
        return parents[0]
    parts = Path(common).parts
    min_depth = 4 if len(parts) >= 2 and parts[1] in ("Users", "home") else 3
    return common if len(parts) >= min_depth else parents[0]


def read_subagent_meta(sess_dir: Path) -> tuple[list[str], list[str]]:
    """(child conversationIds, workspace paths) from `.system_generated/subagents/*.json`."""
    sub_dir = sess_dir / ".system_generated" / "subagents"
    if not sub_dir.is_dir():
        return [], []
    children: list[str] = []
    workspaces: list[str] = []
    for path in sorted(sub_dir.glob("*.json"))[:SUB_FILES_MAX]:
        try:
            raw: object = json.loads(path.read_text(encoding="utf-8", errors="replace"))
        except (OSError, ValueError):
            continue
        meta = as_dict(raw)
        cid = as_str(meta.get("conversationId"))
        if cid and SESSION_ID_RE.fullmatch(cid):
            children.append(cid)
        for uri in as_list(meta.get("workspaceUris")):
            text = as_str(uri)
            if text.startswith("file://"):
                workspaces.append(text.removeprefix("file://"))
    return children, workspaces


def _head_facts(path: Path) -> tuple[str, list[str], str] | None:
    """(derived workspace root, explicit Cwd list, created_day), or None on read failure."""
    assert CLAUDE_HEAD_LINES_MAX > 0 and CLAUDE_HEAD_BYTES_MAX > 0, "head bounds are positive"
    day = ""
    explicit_cwds: list[str] = []
    dir_cands: list[str] = []
    file_cands: list[str] = []
    try:
        with path.open("rb") as handle:
            head = handle.read(CLAUDE_HEAD_BYTES_MAX)
    except OSError:
        return None
    for line in head.splitlines()[:CLAUDE_HEAD_LINES_MAX]:
        try:
            value: object = json.loads(line)
        except ValueError:
            continue
        ev = as_dict(value)
        stamp = as_str(ev.get("created_at"))[:DAY_LENGTH]
        day = day or (stamp if DAY_RE.fullmatch(stamp) else "")
        for tc in as_list(ev.get("tool_calls")):
            args = as_dict(as_dict(tc).get("args"))
            cwd_val = unwrap_arg(args.get("Cwd"))
            if cwd_val.startswith("/"):
                explicit_cwds.append(cwd_val)
            for key in DIR_ARG_KEYS:
                val = unwrap_arg(args.get(key))
                if val.startswith("/"):
                    dir_cands.append(val)
            for key in FILE_ARG_KEYS:
                val = unwrap_arg(args.get(key))
                if val.startswith("/"):
                    file_cands.append(val)
    derived = _derive_workspace_root(dir_cands, file_cands)
    return derived, explicit_cwds, day


def derive_session_workspace(sess_dir: Path) -> tuple[str, str, str]:
    """(workspace_label, workspace_root, eval_check_root) for one Antigravity session folder."""
    _, workspaces = read_subagent_meta(sess_dir)
    if workspaces:
        root = workspaces[0]
        return clean_name(Path(root).name), root, root
    transcript = sess_dir / ".system_generated" / "logs" / "transcript.jsonl"
    facts = _head_facts(transcript) if transcript.is_file() else None
    if facts is None:
        return OTHER, "", ""
    derived, explicit_cwds, _ = facts
    eval_root = explicit_cwds[0] if explicit_cwds else ""
    if derived:
        return clean_name(Path(derived).name), derived, eval_root
    return OTHER, "", eval_root


def find_antigravity_sessions(brain_dir: Path, sessions_max: int) -> list[SessionRef] | str:
    """Top-level Antigravity sessions under `brain_dir`, with subagents attached."""
    assert sessions_max > 0, "the session cap is positive"
    if not brain_dir.is_dir():
        return f"{brain_dir.name} is not a directory"
    entries = _list_bounded(brain_dir, max(STORE_ENTRIES_MAX, SESSIONS_MAX))
    if isinstance(entries, str):
        return entries
    by_id: dict[str, Path] = {}
    children_of: dict[str, list[str]] = {}
    ws_of: dict[str, list[str]] = {}
    child_ids: set[str] = set()
    for sess_dir in entries:
        if not sess_dir.is_dir() or SESSION_ID_RE.fullmatch(sess_dir.name) is None:
            continue
        transcript = sess_dir / ".system_generated" / "logs" / "transcript.jsonl"
        if not transcript.is_file():
            continue
        by_id[sess_dir.name] = transcript
        kids, workspaces = read_subagent_meta(sess_dir)
        children_of[sess_dir.name] = kids
        ws_of[sess_dir.name] = workspaces
        child_ids.update(kids)
    eval_roots = [Path(r).resolve() for r in EVAL_ROOT_NAMES]
    refs: list[SessionRef] = []
    for cid, transcript in sorted(by_id.items()):
        if cid in child_ids:
            continue
        ref = _build_ref(cid, transcript, by_id, children_of, ws_of, eval_roots)
        refs.append(ref)
        if len(refs) > sessions_max:
            return f"over {sessions_max} sessions"
    return refs


def _collect_sub_paths(
    cid: str, by_id: dict[str, Path], children_of: dict[str, list[str]]
) -> list[Path] | None:
    """BFS attached subagent transcript paths up to SUB_FILES_MAX, or None if over bound."""
    sub_paths: list[Path] = []
    queue = list(children_of.get(cid, ()))
    seen: set[str] = {cid}
    while queue:  # bounded by SUB_FILES_MAX
        sub_id = queue.pop(0)
        if sub_id in seen:
            continue
        seen.add(sub_id)
        if sub_id in by_id:
            if len(sub_paths) >= SUB_FILES_MAX:
                return None
            sub_paths.append(by_id[sub_id])
            queue.extend(children_of.get(sub_id, ()))
    return sub_paths


def _skip_ref(cid: str, transcript: Path, reason: str) -> SessionRef:
    return SessionRef(
        harness="antigravity",
        session_id=cid,
        tree="main",
        path=transcript,
        sub_paths=(),
        cwds=(),
        created_day="",
        skip_reason=reason,
        source_bytes=0,
        source_mtime_ms=0,
    )


def _build_ref(
    cid: str,
    transcript: Path,
    by_id: dict[str, Path],
    children_of: dict[str, list[str]],
    ws_of: dict[str, list[str]],
    eval_roots: list[Path],
) -> SessionRef:
    sub_paths = _collect_sub_paths(cid, by_id, children_of)
    if sub_paths is None:
        return _skip_ref(cid, transcript, OVER_BOUND)
    head = _head_facts(transcript)
    sources = _sources([transcript, *sub_paths])
    if head is None or sources is None:
        return _skip_ref(cid, transcript, UNREADABLE)
    derived_root, explicit_cwds, day = head
    ws_uris = ws_of.get(cid, [])
    eval_root = ws_uris[0] if ws_uris else (explicit_cwds[0] if explicit_cwds else "")
    is_eval = bool(eval_root) and is_eval_traffic((eval_root,), eval_roots)
    chosen = eval_root if is_eval else (ws_uris[0] if ws_uris else derived_root)
    return SessionRef(
        harness="antigravity",
        session_id=cid,
        tree="main",
        path=transcript,
        sub_paths=tuple(sub_paths),
        cwds=(chosen,) if chosen else (),
        created_day=day,
        skip_reason=EVAL if is_eval else "",
        source_bytes=sources[0],
        source_mtime_ms=sources[1],
    )


# scanning


@dataclass
class _TurnBuf:
    key: str
    first_ms: int | None = None
    last_ms: int | None = None
    model_calls: int = 0
    input_tokens: int | None = None
    output_tokens: int | None = None
    cache_read_tokens: int | None = None


@dataclass
class _StepBuf:
    turn: int
    group: int
    tool: str
    tool_class: str
    args_hash: str
    target_hash: str | None
    status: str
    exit_code: int | None
    started_ms: int | None
    duration_ms: int | None


@dataclass
class _Scan:
    turns: list[_TurnBuf] = field(default_factory=lambda: list[_TurnBuf]())
    steps: list[_StepBuf] = field(default_factory=lambda: list[_StepBuf]())
    model: str = ""
    first_ms: int | None = None
    last_ms: int | None = None
    events_total: int = 0
    events_used: int = 0
    malformed: int = 0
    unknown: int = 0
    unpaired: int = 0
    negative: int = 0


def _add_opt(cur: int | None, raw: object) -> int | None:
    if isinstance(raw, int) and not isinstance(raw, bool) and raw >= 0:
        return (cur or 0) + raw
    return cur


def _touch_span(turn: _TurnBuf, scan: _Scan, ms: int | None) -> None:
    if ms is None:
        return
    turn.first_ms = ms if turn.first_ms is None else min(turn.first_ms, ms)
    turn.last_ms = ms if turn.last_ms is None else max(turn.last_ms, ms)
    scan.first_ms = ms if scan.first_ms is None else min(scan.first_ms, ms)
    scan.last_ms = ms if scan.last_ms is None else max(scan.last_ms, ms)


def _step_from_pair(
    turn_idx: int,
    group_idx: int,
    call_ms: int | None,
    call_obj: dict[str, object],
    gen: dict[str, object] | None,
) -> tuple[_StepBuf, bool, bool]:
    raw_tool = as_str(call_obj.get("name"))
    tool = clean_name(raw_tool)
    tool_class = TOOL_CLASS.get(tool, "other")
    raw_args = as_dict(call_obj.get("args"))
    unwrapped: dict[str, object] = {k: unwrap_arg(v) for k, v in raw_args.items()}
    target_hash: str | None = None
    if tool_class in ("read", "write"):
        for key in FILE_ARG_KEYS:
            val = as_str(unwrapped.get(key))
            if val:
                target_hash = short_hash(val)
                break
    if gen is None or as_str(gen.get("status")) == "RUNNING":
        step = _StepBuf(
            turn=turn_idx,
            group=group_idx,
            tool=tool,
            tool_class=tool_class,
            args_hash=args_hash(unwrapped),
            target_hash=target_hash,
            status="unpaired",
            exit_code=None,
            started_ms=call_ms,
            duration_ms=None,
        )
        return step, True, False
    gen_ms = parse_iso_ms(as_str(gen.get("created_at")))
    duration: int | None = None
    negative = False
    if call_ms is not None and gen_ms is not None:
        if gen_ms < call_ms:
            negative = True
            duration = 0
        else:
            duration = gen_ms - call_ms
    rc_raw = gen.get("exit_code")
    rc = rc_raw if isinstance(rc_raw, int) and not isinstance(rc_raw, bool) else None
    gen_status = as_str(gen.get("status"))
    if gen_status == "CANCELED":
        status = "cancelled"
    elif gen_status == "ERROR" or bool(gen.get("error")) or (rc is not None and rc != 0):
        status = "error"
    else:
        status = "ok"
    step_rc = rc if (tool_class == "shell" and rc is not None and rc >= 0) else None
    step = _StepBuf(
        turn=turn_idx,
        group=group_idx,
        tool=tool,
        tool_class=tool_class,
        args_hash=args_hash(unwrapped),
        target_hash=target_hash,
        status=status,
        exit_code=step_rc,
        started_ms=call_ms,
        duration_ms=duration,
    )
    return step, False, negative


def _consume_planner(
    events: list[dict[str, object]],
    idx: int,
    scan: _Scan,
    current: _TurnBuf,
    calls_left: int,
    group_counter: int,
) -> tuple[int, int] | str:
    """Consume one PLANNER_RESPONSE and trailing GENERIC rows; returns (next_idx, next_group)."""
    ev = events[idx]
    ms = parse_iso_ms(as_str(ev.get("created_at")))
    scan.events_used += 1
    _touch_span(current, scan, ms)
    current.model_calls += 1
    model = as_str(ev.get("model"))
    if model and not scan.model:
        scan.model = model
    current.input_tokens = _add_opt(current.input_tokens, ev.get("input_tokens"))
    current.output_tokens = _add_opt(current.output_tokens, ev.get("output_tokens"))
    current.cache_read_tokens = _add_opt(current.cache_read_tokens, ev.get("cache_read_tokens"))
    raw_calls = as_list(ev.get("tool_calls"))
    if len(raw_calls) > BLOCKS_PER_MESSAGE_MAX:
        return OVER_BOUND
    calls = [as_dict(item) for item in raw_calls]
    generics: list[dict[str, object]] = []
    scan_pos = idx + 1
    while scan_pos < len(events) and as_str(events[scan_pos].get("type")) == "GENERIC":
        scan.events_used += 1
        _touch_span(current, scan, parse_iso_ms(as_str(events[scan_pos].get("created_at"))))
        generics.append(events[scan_pos])
        scan_pos += 1
    if calls:
        if len(scan.steps) + len(calls) > calls_left:
            return OVER_BOUND
        turn_idx = len(scan.turns) - 1
        for _, call_obj, gen in pair_antigravity_calls(calls, generics):
            step, is_unpaired, is_neg = _step_from_pair(turn_idx, group_counter, ms, call_obj, gen)
            scan.steps.append(step)
            scan.unpaired += is_unpaired
            scan.negative += is_neg
        group_counter += 1
    return scan_pos, group_counter


def _scan_file(
    path: Path, bounds: tuple[int, int, int], depth: int, sub_key: str
) -> tuple[_Scan, int] | str:
    """Scan one Antigravity transcript.jsonl; str is a Skip reason."""
    lines_max, bytes_max, calls_left = bounds
    loaded = read_events(path, lines_max, bytes_max)
    if isinstance(loaded, str):
        return UNREADABLE if loaded.startswith(("cannot stat", "cannot read")) else OVER_BOUND
    events, parse_errors = loaded
    scan = _Scan(events_total=len(events))
    current = _TurnBuf(key=short_hash(sub_key) if depth == 1 else short_hash(START_KEY))
    scan.turns.append(current)
    idx, group_counter = 0, 0
    while idx < len(events):  # bounded by lines_max
        ev = events[idx]
        ev_type = as_str(ev.get("type"))
        if ev_type in ANTIGRAVITY_IGNORED_TYPES:
            idx += 1
            continue
        if ev_type not in ("USER_INPUT", "PLANNER_RESPONSE", "GENERIC"):
            scan.unknown += 1
            idx += 1
            continue
        ms = parse_iso_ms(as_str(ev.get("created_at")))
        if ev_type == "USER_INPUT":
            scan.events_used += 1
            if depth == 0 and (current.model_calls > 0 or current.first_ms is not None):
                current = _TurnBuf(key=short_hash(f"u:{idx}"))
                scan.turns.append(current)
            _touch_span(current, scan, ms)
            idx += 1
        elif ev_type == "GENERIC":
            scan.events_used += 1
            _touch_span(current, scan, ms)
            idx += 1
        else:
            stepped = _consume_planner(events, idx, scan, current, calls_left, group_counter)
            if isinstance(stepped, str):
                return stepped
            idx, group_counter = stepped
    return scan, parse_errors


def _turn_record(index: int, depth: int, turn: _TurnBuf, steps: list[StepRecord]) -> TurnRecord:
    groups: dict[int, int] = {}
    for step in steps:
        if step.dispatch_group is not None:
            groups[step.dispatch_group] = groups.get(step.dispatch_group, 0) + 1
    return TurnRecord(
        turn_index=index,
        turn_key=turn.key,
        depth=depth,
        parent_turn_index=None,
        started_ms=turn.first_ms,
        ended_ms=turn.last_ms,
        stop_reason=None,
        steps=len(steps),
        errors=sum(s.status == "error" for s in steps),
        model_calls=turn.model_calls,
        credits=None,
        input_tokens=turn.input_tokens,
        output_tokens=turn.output_tokens,
        cache_read_tokens=turn.cache_read_tokens,
        cache_creation_tokens=None,
        permission_wait_ms=None,
        parallel_groups=sum(1 for n in groups.values() if n >= 2),
    )


def _malformed_gate(scans: list[_Scan]) -> bool:
    used = sum(s.events_used for s in scans)
    bad = sum(s.malformed for s in scans)
    return used > 0 and bad * 100 > used * ANTIGRAVITY_MALFORMED_MAX_PERCENT


def read_antigravity_session(ref: SessionRef, lines_max: int, bytes_max: int) -> SessionData | Skip:
    """One Antigravity session as validated-shape records, or a Skip."""
    assert ref.harness == "antigravity" and ref.skip_reason == "", "a readable ref"
    assert lines_max > 0 and bytes_max > 0, "bounds are positive"
    fresh = _sources([ref.path, *ref.sub_paths])
    if fresh is None:
        return Skip(ref.session_id, "antigravity", UNREADABLE)
    ref = replace(ref, source_bytes=fresh[0], source_mtime_ms=fresh[1])
    main = _scan_file(ref.path, (lines_max, bytes_max, STEPS_PER_SESSION_MAX), 0, ref.session_id)
    if isinstance(main, str):
        return Skip(ref.session_id, "antigravity", main)
    scans, parse_errors = [main[0]], main[1]
    calls_left = STEPS_PER_SESSION_MAX - len(main[0].steps)
    subs: list[_Scan] = []
    for path in ref.sub_paths[:SUB_FILES_MAX]:
        sub_cid = path.parent.parent.parent.name
        loaded = _scan_file(path, (lines_max, bytes_max, calls_left), 1, sub_cid)
        if isinstance(loaded, str):
            return Skip(ref.session_id, "antigravity", loaded)
        calls_left -= len(loaded[0].steps)
        subs.append(loaded[0])
        parse_errors += loaded[1]
    assert calls_left >= 0, "step budget held across files"
    subs.sort(key=lambda s: (s.first_ms is None, s.first_ms or 0, s.turns[0].key))
    scans.extend(subs)
    if _malformed_gate(scans):
        return Skip(ref.session_id, "antigravity", UNKNOWN_FORMAT)
    return _assemble(ref, scans, parse_errors)


def _to_step_record(index: int, turn_index: int, dispatch_group: int, step: _StepBuf) -> StepRecord:
    return StepRecord(
        step_index=index,
        turn_index=turn_index,
        dispatch_group=dispatch_group,
        tool=step.tool,
        tool_class=step.tool_class,
        args_hash=step.args_hash,
        target_hash=step.target_hash,
        status=step.status,
        exit_code=step.exit_code,
        started_ms=step.started_ms,
        duration_ms=step.duration_ms,
        permission_wait_ms=None,
        shape=None,
    )


def _assemble(ref: SessionRef, scans: list[_Scan], parse_errors: int) -> SessionData:
    main, subs = scans[0], scans[1:]
    steps: list[StepRecord] = []
    group_offset = 0
    for step in main.steps:
        steps.append(_to_step_record(len(steps), step.turn, step.group, step))
        group_offset = max(group_offset, step.group + 1)
    for sub_idx, sub in enumerate(subs):
        turn_index = len(main.turns) + sub_idx
        local_max = 0
        for step in sub.steps:
            steps.append(_to_step_record(len(steps), turn_index, group_offset + step.group, step))
            local_max = max(local_max, step.group + 1)
        group_offset += local_max
    by_turn: list[list[StepRecord]] = [[] for _ in range(len(main.turns) + len(subs))]
    for step in steps:
        by_turn[step.turn_index].append(step)
    turns = [_turn_record(i, 0, t, by_turn[i]) for i, t in enumerate(main.turns)]
    for sub_idx, sub in enumerate(subs):
        turn_index = len(main.turns) + sub_idx
        turns.append(_turn_record(turn_index, 1, sub.turns[0], by_turn[turn_index]))
    cwd = ref.cwds[0] if ref.cwds else ""
    line = SessionRecord(
        schema_version=SCHEMA_VERSION,
        reader_version=READER_VERSION,
        rule_version=RULE_VERSION,
        harness="antigravity",
        tree="main",
        session_id=ref.session_id,
        harness_version=None,
        model_label=clean_name(main.model) if main.model else None,
        workspace_hash=short_hash(cwd) if cwd else short_hash(OTHER),
        workspace_label=clean_name(Path(cwd).name) if cwd else OTHER,
        created_day=ref.created_day,
        source_bytes=ref.source_bytes,
        source_mtime_ms=ref.source_mtime_ms,
        parse_errors=parse_errors,
        malformed_events=sum(s.malformed for s in scans),
        unknown_events=sum(s.unknown for s in scans),
        events_used=sum(s.events_used for s in scans),
        events_total=sum(s.events_total for s in scans),
        unpaired_calls=sum(s.unpaired for s in scans),
        usage_conflicts=0,
        negative_durations=sum(s.negative for s in scans),
        turns=len(turns),
        steps=len(steps),
    )
    return SessionData(line, tuple(turns), tuple(steps))
