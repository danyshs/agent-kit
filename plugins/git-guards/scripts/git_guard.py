#!/usr/bin/env python3
"""PreToolUse(Bash) guard for git pushes and gh pr lookups.

Two gates, both fail-closed on their own inputs only:
- fork_pr: a bare `gh pr <verb>` in a repo with two or more remotes and no gh default
  repo resolves against the wrong base and silently reports nothing. Pass --repo, set
  the default once, or override with GH_FORK_OK=1.
- pre_push: `git push --no-verify` skips review, and the first push of a branch that
  never got a tiger-style review pass goes out unreviewed. Write the review stamp
  (<git-dir>/review-stamp = the reviewed HEAD) or override with REVIEW_DONE=1.

A third consecutive refusal of one gate names the bypass; any pass resets its counter.
Exit 0 allows, exit 2 refuses with one stderr line. Standard library only.
"""

from __future__ import annotations

import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import cast

RUN_TIMEOUT_SECONDS = 2.0
STDIN_BYTES_MAX = 16 * 1024 * 1024
DENIALS_ESCALATE_AFTER = 3
GH_PR_PATTERN = re.compile(r"\bgh\s+pr\s+(view|checks|status|diff|comment|review|list)\b")
REPO_FLAG_PATTERN = re.compile(r"(--repo\b|(?:^|\s)-R\b)")
PUSH_PATTERN = re.compile(r"\bgit\s+(?:-[A-Za-z]+\s+\S+\s+)*push\b")
NO_VERIFY_PATTERN = re.compile(r"(--no-verify\b|(?:^|\s)-n(?:\s|$))")
BYPASS_TOKEN = "REVIEW_DONE=1"

Record = dict[str, object]


class Refusal(Exception):
    """A decision to refuse; the message is the whole stderr line after 'git-guard: '."""


def run(command: list[str], cwd: str) -> tuple[int, str]:
    """One bounded subprocess call; a timeout or missing binary reads as failure."""
    try:
        done = subprocess.run(
            command, cwd=cwd, capture_output=True, timeout=RUN_TIMEOUT_SECONDS, check=False
        )
    except (OSError, subprocess.TimeoutExpired):
        return 1, ""
    return done.returncode, done.stdout.decode(errors="replace")


def as_object(value: object) -> dict[str, object] | None:
    if not isinstance(value, dict):
        return None
    typed = cast("dict[object, object]", value)  # isinstance proved a dict; keys are str
    return {str(key): item for key, item in typed.items()}


def field(value: object, *keys: str) -> object:
    for key in keys:
        record = as_object(value)
        if record is None:
            return None
        value = record.get(key)
    return value


# -- denial state: tempdir file keyed by session, counts per gate; corrupt reads as zero


def denial_path(session_id: str) -> Path:
    digest = hashlib.sha256(session_id.encode()).hexdigest()[:16]
    return Path(tempfile.gettempdir()) / f"agent-kit-git-guard-{digest}.json"


def load_counts(session_id: str) -> dict[str, int]:
    path = denial_path(session_id)
    try:
        data: object = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    rows = as_object(field(data, "counts"))
    counts: dict[str, int] = {}
    for key in ("fork_pr", "pre_push"):
        value = None if rows is None else rows.get(key)
        if value is None:
            counts[key] = 0  # a hand-pruned row reads as zero, not as corruption
        elif isinstance(value, bool) or not isinstance(value, int) or value < 0:
            return {}  # one bad value indicts the file: reset, never guess
        else:
            counts[key] = value
    return counts


def save_counts(session_id: str, counts: dict[str, int]) -> None:
    path = denial_path(session_id)
    try:
        path.write_text(
            json.dumps({"version": 1, "counts": counts}, separators=(",", ":")),
            encoding="utf-8",
        )
    except OSError as error:
        print(f"git-guard: note: {path} not saved ({error})", file=sys.stderr)


def denial_bump(session_id: str, key: str) -> int:
    counts = load_counts(session_id)
    counts[key] = counts.get(key, 0) + 1
    save_counts(session_id, counts)
    return counts[key]


def denial_clear(session_id: str, key: str) -> None:
    counts = load_counts(session_id)
    if counts.get(key, 0) == 0:
        return
    counts[key] = 0
    save_counts(session_id, counts)


def refusal_for(session_id: str, key: str, plain: str, escalated: str) -> Refusal:
    if denial_bump(session_id, key) >= DENIALS_ESCALATE_AFTER:
        return Refusal(escalated)
    return Refusal(plain)


# -- gate 1: fork-pr-check (a bare gh pr in a multi-remote repo is not evidence of absence)


def check_fork_pr(session_id: str, command: str, cwd: str) -> None:
    if GH_PR_PATTERN.search(command) is None:
        return
    if REPO_FLAG_PATTERN.search(command) is not None:
        return
    if "GH_FORK_OK=1" in command:
        denial_clear(session_id, "fork_pr")
        return
    status, out = run(["git", "-C", cwd, "remote"], cwd)
    remotes = [line for line in out.split("\n") if line.strip()] if status == 0 else []
    if len(remotes) < 2:
        denial_clear(session_id, "fork_pr")
        return
    status, out = run(["gh", "repo", "set-default", "--view"], cwd)
    if status == 0 and out.strip():
        denial_clear(session_id, "fork_pr")
        return
    raise refusal_for(
        session_id,
        "fork_pr",
        "refused: multiple git remotes found and no gh default repo is set; fix: run"
        " 'gh repo set-default <upstream-owner>/<repo>' once, or pass"
        " '--repo <upstream-owner>/<repo>'",
        "refused (3rd consecutive denial): bare 'gh pr' in a multi-remote repo with no"
        " default; fix: pass '--repo <owner>/<repo>', set default with 'gh repo"
        " set-default', or prefix with 'GH_FORK_OK=1' to override",
    )


# -- gate 2: pre-push (--no-verify, and a branch's first push without a review stamp)


def pushed_refspec(command: str) -> str | None:
    """The refspec a push command names, else None (push the current branch)."""
    words = command.split()
    push_at = next((i for i, word in enumerate(words) if word == "push"), None)
    if push_at is None:
        return None
    rest: list[str] = []
    skip_next = False
    for word in words[push_at + 1 :]:
        if skip_next:
            skip_next = False
            continue
        if word.startswith("-"):
            skip_next = word in ("-C", "--git-dir", "--work-tree", "--repo", "-b")  # eats a path
            continue
        rest.append(word)
    if not rest:
        return None
    if len(rest) == 1:
        return None  # only a remote was named: push the current branch
    return rest[1]


def refspec_branch(refspec: str) -> str | None:
    """The local branch a refspec pushes, or None for deletes and odd refspecs."""
    if refspec.startswith(":") or refspec.startswith("+:"):
        return None  # a delete refspec never carries a review payload
    local = refspec.lstrip("+").split(":", 1)[0]
    return local if local else None


def git_dir(cwd: str) -> Path | None:
    status, out = run(["git", "-C", cwd, "rev-parse", "--git-dir"], cwd)
    if status != 0:
        return None
    path = Path(out.strip())
    return path if path.is_absolute() else (Path(cwd) / path).resolve()


def check_pre_push(session_id: str, command: str, cwd: str) -> None:
    if PUSH_PATTERN.search(command) is None:
        return
    if BYPASS_TOKEN in command:
        denial_clear(session_id, "pre_push")
        return
    if NO_VERIFY_PATTERN.search(command) is not None:
        raise refusal_for(
            session_id,
            "pre_push",
            "refused: 'git push --no-verify' skips review and repo hooks; fix: push"
            " without --no-verify after running tiger-style review mode",
            "refused (3rd consecutive denial): '--no-verify' blocked; fix: run review"
            " mode first, or prefix intentionally with 'REVIEW_DONE=1 git push"
            " --no-verify ...'",
        )
    if re.search(r"(--delete\b|(?:^|\s)-d(?:\s|$))", command) is not None:
        denial_clear(session_id, "pre_push")
        return
    status, out = run(["git", "-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"], cwd)
    branch = refspec_branch(pushed_refspec(command) or "") if pushed_refspec(command) else None
    if branch is None:
        branch = out.strip() if status == 0 else ""
    if branch in ("", "main", "master", "HEAD"):
        denial_clear(session_id, "pre_push")
        return
    status, _ = run(
        [
            "git",
            "-C",
            cwd,
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            f"{branch}@{{upstream}}",
        ],
        cwd,
    )
    if status == 0:
        denial_clear(session_id, "pre_push")
        return  # the branch is already on the remote: not a first push
    status, out = run(["git", "-C", cwd, "rev-parse", "HEAD"], cwd)
    if status != 0:
        return  # no commits at all: nothing pushes; nothing to check either
    head = out.strip()
    repository = git_dir(cwd)
    stamp = ""
    if repository is not None:
        try:
            stamp = (repository / "review-stamp").read_text(encoding="utf-8").strip()
        except OSError:
            stamp = ""
    if stamp == head:
        denial_clear(session_id, "pre_push")
        return
    short = head[:8]
    raise refusal_for(
        session_id,
        "pre_push",
        f"refused: first push of branch '{branch}' has no review stamp for HEAD"
        f" ({short}); fix: run tiger-style review mode, then write the stamp:"
        ' git rev-parse HEAD > "$(git rev-parse --git-dir)/review-stamp"',
        f"refused (3rd consecutive denial): first push of '{branch}' unreviewed;"
        " fix: write the review stamp after reviewing, or prefix intentionally with"
        f" 'REVIEW_DONE=1 git push ...'",
    )


# -- entry


def read_hook_input() -> Record:
    raw = sys.stdin.buffer.read(STDIN_BYTES_MAX + 1)
    if len(raw) > STDIN_BYTES_MAX:
        raise Refusal("refused: hook input over 16 MB; fix: check the hook setup")
    try:
        value: object = json.loads(raw)
    except ValueError as error:
        raise Refusal(
            f"refused: hook input is not JSON ({error}); fix: check the hook setup"
        ) from error
    record = as_object(value)
    if record is None:
        raise Refusal("refused: hook input is not a JSON object; fix: check the hook setup")
    return record


def main() -> int:
    try:
        hook_input = read_hook_input()
        command = field(hook_input, "tool_input", "command")
        cwd_value = field(hook_input, "cwd")
        session_value = hook_input.get("session_id")
        if not isinstance(command, str) or not command:
            return 0  # nothing to check; a refuse here would block every Bash call
        cwd = cwd_value if isinstance(cwd_value, str) and cwd_value else "."
        session_id = session_value if isinstance(session_value, str) else "none"
        check_fork_pr(session_id, command, cwd)
        check_pre_push(session_id, command, cwd)
    except Refusal as refusal:
        print(f"git-guard: {refusal}", file=sys.stderr)
        return 2
    except Exception as error:  # noqa: BLE001 -- any crash is reported, never raised
        print(
            f"git-guard: python failure: {type(error).__name__}: {error};"
            " fix: report this to the git-guards plugin",
            file=sys.stderr,
        )
        return 0  # fail open for crashes: a broken checker must not block all pushes
    return 0


if __name__ == "__main__":
    sys.exit(main())
