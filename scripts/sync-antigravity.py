#!/usr/bin/env python3
"""Sync agent-kit plugins into native Antigravity plugin bundles.

Writes clean Antigravity plugin directories under --dest (default ~/.gemini/config/plugins):
- plugin.json (name, description, version, author)
- rules/AGENTS.md (with @PLUGIN_ROOT@ resolved to the installed directory)
- agents/*.md (Claude tool strings converted to Antigravity YAML lists)
- hooks.json at plugin root (only for runtime hooks: guards, git-guards, attention-levels,
  turn-sound)
- skills/ and scripts/ copied verbatim

Preserves runtime `.in_use/` directories, checks global plugin `name` collisions across
--dest, workspace `.agents/plugins`, and Antigravity builtin plugins before writing, and
validates every synced plugin with `agy plugin validate --strict` when `agy` is on PATH.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import cast

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_DEST = Path("~/.gemini/config/plugins").expanduser()
DEFAULT_BUILTIN = Path("~/.gemini/antigravity/builtin/plugins").expanduser()
PERSONAL_PLUGINS = ("attention-levels", "code-voice", "session-ctl", "turn-sound")
MANIFEST_FIELDS = ("name", "displayName", "description", "version", "author", "logo")

NATIVE_HOOKS: dict[str, dict[str, object]] = {
    "guards": {
        "guards": {
            "PreToolUse": [
                {
                    "matcher": "invoke_subagent",
                    "hooks": [
                        {
                            "type": "command",
                            "command": "python3 ./scripts/agy_guard.py agent",
                            "timeout": 10,
                        }
                    ],
                },
                {
                    "matcher": "*",
                    "hooks": [
                        {
                            "type": "command",
                            "command": "python3 ./scripts/agy_guard.py turn",
                            "timeout": 10,
                        }
                    ],
                },
            ]
        }
    },
    "git-guards": {
        "git-guards": {
            "PreToolUse": [
                {
                    "matcher": "run_command",
                    "hooks": [
                        {
                            "type": "command",
                            "command": "python3 ./scripts/git_guard.py --harness agy",
                            "timeout": 10,
                        }
                    ],
                }
            ]
        }
    },
    "attention-levels": {
        "attention-levels": {
            "PreInvocation": [
                {
                    "type": "command",
                    "command": "python3 ./scripts/attention.py --harness agy",
                    "timeout": 10,
                }
            ]
        }
    },
    "turn-sound": {
        "turn-sound": {
            "Stop": [
                {
                    "type": "command",
                    "command": "sh ./scripts/beep.sh --harness agy",
                    "timeout": 10,
                }
            ]
        }
    },
    "session-ctl": {
        "session-ctl": {
            "PreToolUse": [
                {
                    "matcher": "run_command|call_mcp_tool|invoke_subagent",
                    "hooks": [
                        {
                            "type": "command",
                            "command": "./bin/session-ctl hook --event pretool",
                            "timeout": 5,
                        }
                    ],
                }
            ],
            "PreInvocation": [
                {
                    "type": "command",
                    "command": "./bin/session-ctl hook --event preinv",
                    "timeout": 5,
                }
            ],
            "Stop": [
                {
                    "type": "command",
                    "command": "./bin/session-ctl hook --event stop",
                    "timeout": 10,
                }
            ],
        }
    },
}


def as_dict(value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        return {}
    typed = cast("dict[object, object]", value)
    return {str(k): v for k, v in typed.items()}


def discover_sources(
    repo_root: Path, include_personal: bool, include_starter: bool
) -> list[tuple[str, Path, bool]]:
    """Return [(plugin_name, source_dir, is_personal)] sorted by name."""
    items: list[tuple[str, Path, bool]] = []
    plugins_dir = repo_root / "plugins"
    for entry in sorted(plugins_dir.iterdir()):
        if not entry.is_dir():
            continue
        if entry.name == "starter" and not include_starter:
            continue
        if (entry / ".claude-plugin" / "plugin.json").is_file():
            items.append((entry.name, entry, False))
    if include_personal:
        personal_dir = repo_root / "personal"
        for name in PERSONAL_PLUGINS:
            entry = personal_dir / name
            if (entry / ".claude-plugin" / "plugin.json").is_file():
                items.append((name, entry, True))
    return items


def build_manifest(src_dir: Path) -> dict[str, object]:
    raw = json.loads((src_dir / ".claude-plugin" / "plugin.json").read_text(encoding="utf-8"))
    source = as_dict(raw)
    manifest: dict[str, object] = {}
    for key in MANIFEST_FIELDS:
        if key in source and source[key] is not None:
            manifest[key] = source[key]
    manifest.setdefault("name", src_dir.name)
    return manifest


def declared_name(plugin_dir: Path) -> str | None:
    """Plugin's declared `name` from its manifest (or directory name if manifest exists)."""
    for candidate in (
        plugin_dir / "plugin.json",
        plugin_dir / ".antigravity-plugin" / "plugin.json",
        plugin_dir / ".gemini-plugin" / "plugin.json",
        plugin_dir / ".claude-plugin" / "plugin.json",
    ):
        if candidate.is_file():
            try:
                data = as_dict(json.loads(candidate.read_text(encoding="utf-8")))
            except (OSError, ValueError):
                return plugin_dir.name
            name = data.get("name")
            return name if isinstance(name, str) and name else plugin_dir.name
    return None


def check_collisions(
    planned: list[tuple[str, Path, str]],
    dest: Path,
    workspace: Path | None,
    builtin_dir: Path | None,
) -> list[str]:
    """Fail closed if any planned plugin name collides with another plugin directory."""
    planned_targets = {target.resolve() for _, target, _ in planned}
    seen_names: dict[str, Path] = {}
    errors: list[str] = []
    for _, target, name in planned:
        if name in seen_names:
            errors.append(f"duplicate synced name {name!r}: {seen_names[name]} and {target}")
        seen_names[name] = target.resolve()

    roots: list[Path] = [dest]
    if workspace is not None:
        roots.append(workspace / ".agents" / "plugins")
    if builtin_dir is not None:
        roots.append(builtin_dir)

    for root in roots:
        if not root.is_dir():
            continue
        for entry in sorted(root.iterdir()):
            if not entry.is_dir():
                continue
            resolved = entry.resolve()
            if resolved in planned_targets:
                continue
            existing = declared_name(entry)
            if existing is not None and existing in seen_names:
                errors.append(
                    f"name collision for {existing!r}: synced {seen_names[existing]} vs {entry}"
                )
    return errors


def load_rule_text(
    repo_root: Path, name: str, src_dir: Path, is_personal: bool, target_dir: Path
) -> str | None:
    text: str | None = None
    if not is_personal:
        md_path = repo_root / "rules" / f"{name}.md"
        if md_path.is_file():
            text = md_path.read_text(encoding="utf-8")
    if text is None:
        json_path = src_dir / "rules" / f"{name}.1.json"
        if json_path.is_file():
            data = as_dict(json.loads(json_path.read_text(encoding="utf-8")))
            hso = as_dict(data.get("hookSpecificOutput"))
            ctx = hso.get("additionalContext")
            if isinstance(ctx, str) and ctx.strip():
                text = ctx
    if text is None:
        return None
    resolved_root = str(target_dir.resolve())
    return text.replace("@PLUGIN_ROOT@", resolved_root).rstrip("\n") + "\n"


def convert_agent_markdown(raw: str) -> str:
    """Convert Claude agent YAML frontmatter (`tools: Read, ...`, `model: ...`) to Antigravity."""
    match = re.match(r"^---\n(.*?)\n---\n(.*)$", raw, re.DOTALL)
    if match is None:
        return raw
    front, body = match.group(1), match.group(2)
    out_lines: list[str] = []
    for line in front.splitlines():
        if re.match(r"^\s*model\s*:", line):
            continue  # Claude model alias (e.g. sonnet) is invalid in Antigravity
        if re.match(r"^\s*tools\s*:\s*[^\[].*$", line):
            # Read/Grep/Glob read-only set maps to Antigravity's built-in read_file tool
            out_lines.append("tools: [read_file]")
            continue
        out_lines.append(line)
    return "---\n" + "\n".join(out_lines) + "\n---\n" + body


def sync_one(
    repo_root: Path, name: str, src_dir: Path, is_personal: bool, dest: Path
) -> tuple[Path, list[str]]:
    target = dest / name
    target.mkdir(parents=True, exist_ok=True)
    # Remove everything inside target except Antigravity's runtime .in_use/ directory
    for child in list(target.iterdir()):
        if child.name == ".in_use":
            continue
        if child.is_dir() and not child.is_symlink():
            shutil.rmtree(child)
        else:
            child.unlink()

    manifest = build_manifest(src_dir)
    (target / "plugin.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    parts: list[str] = []

    if (src_dir / "skills").is_dir():
        shutil.copytree(src_dir / "skills", target / "skills")
        skill_count = sum(1 for p in (target / "skills").glob("*/SKILL.md"))
        parts.append(f"skills={skill_count}")

    if (src_dir / "scripts").is_dir():
        shutil.copytree(src_dir / "scripts", target / "scripts")
        parts.append("scripts")

    if (src_dir / "mcp_config.json").is_file():
        shutil.copy2(src_dir / "mcp_config.json", target / "mcp_config.json")
        parts.append("mcp=1")

    for extra_dir in ("bin", "sidecars", "assets", "presets", "brief"):
        if (src_dir / extra_dir).is_dir():
            shutil.copytree(src_dir / extra_dir, target / extra_dir)
            parts.append(extra_dir)

    rule_text = load_rule_text(repo_root, name, src_dir, is_personal, target)
    if rule_text is not None:
        rules_dir = target / "rules"
        rules_dir.mkdir(parents=True, exist_ok=True)
        (rules_dir / "AGENTS.md").write_text(rule_text, encoding="utf-8")
        parts.append("rules=1")

    if (src_dir / "agents").is_dir():
        agents_dir = target / "agents"
        agents_dir.mkdir(parents=True, exist_ok=True)
        count = 0
        for agent_file in sorted((src_dir / "agents").glob("*.md")):
            converted = convert_agent_markdown(agent_file.read_text(encoding="utf-8"))
            (agents_dir / agent_file.name).write_text(converted, encoding="utf-8")
            count += 1
        parts.append(f"agents={count}")

    if name in NATIVE_HOOKS:
        (target / "hooks.json").write_text(
            json.dumps(NATIVE_HOOKS[name], indent=2) + "\n", encoding="utf-8"
        )
        parts.append("hooks=native")

    return target, parts


def validate_plugins(targets: list[Path]) -> list[str]:
    agy = shutil.which("agy")
    if agy is None:
        print("sync-antigravity: note: `agy` not on PATH; skipping validation", file=sys.stderr)
        return []
    failures: list[str] = []
    for target in targets:
        done = subprocess.run(
            [agy, "plugin", "validate", "--strict", str(target)],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        if done.returncode != 0:
            msg = (done.stdout + "\n" + done.stderr).strip()
            failures.append(f"{target.name}: {msg}")
    return failures


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Sync agent-kit plugins into Antigravity.")
    parser.add_argument("--dest", type=Path, default=DEFAULT_DEST)
    parser.add_argument("--repo-root", type=Path, default=REPO_ROOT)
    parser.add_argument("--workspace", type=Path, default=None)
    parser.add_argument("--builtin-dir", type=Path, default=DEFAULT_BUILTIN)
    parser.add_argument("--include-personal", action="store_true")
    parser.add_argument("--include-starter", action="store_true")
    parser.add_argument("--no-validate", action="store_true")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    opts = parse_args(sys.argv[1:] if argv is None else argv)
    repo_root: Path = opts.repo_root.expanduser().resolve()
    dest: Path = opts.dest.expanduser()
    workspace: Path | None = opts.workspace.expanduser() if opts.workspace else repo_root
    builtin_dir: Path | None = opts.builtin_dir.expanduser() if opts.builtin_dir else None

    sources = discover_sources(repo_root, opts.include_personal, opts.include_starter)
    if not sources:
        print("sync-antigravity: error: no source plugins found", file=sys.stderr)
        return 1

    planned: list[tuple[str, Path, str]] = []
    for name, src_dir, _ in sources:
        manifest = build_manifest(src_dir)
        planned.append((name, dest / name, str(manifest["name"])))

    collisions = check_collisions(planned, dest, workspace, builtin_dir)
    if collisions:
        for err in collisions:
            print(f"sync-antigravity: collision: {err}", file=sys.stderr)
        return 1

    dest.mkdir(parents=True, exist_ok=True)
    synced: list[Path] = []
    for name, src_dir, is_personal in sources:
        target, parts = sync_one(repo_root, name, src_dir, is_personal, dest)
        synced.append(target)
        detail = ", ".join(parts) if parts else "manifest-only"
        print(f"synced {name}: {detail} -> {target}")

    if not opts.no_validate:
        failures = validate_plugins(synced)
        if failures:
            for fail in failures:
                print(f"sync-antigravity: validation FAILED: {fail}", file=sys.stderr)
            return 1
        if shutil.which("agy") is not None:
            print(f"validated {len(synced)} plugins with `agy plugin validate --strict`: OK")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
