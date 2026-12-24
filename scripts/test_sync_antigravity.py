"""Unit tests for scripts/sync-antigravity.py (never touches ~/.gemini/config/plugins)."""

from __future__ import annotations

import importlib.util
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / "scripts" / "sync-antigravity.py"


def _load_sync() -> Any:
    spec = importlib.util.spec_from_file_location("sync_antigravity", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class SyncAntigravityTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.dest = self.root / "plugins"
        self.builtin = self.root / "builtin"
        self.builtin.mkdir()

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def run_sync(self, *extra: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                "-I",
                str(SCRIPT),
                "--dest",
                str(self.dest),
                "--builtin-dir",
                str(self.builtin),
                *extra,
            ],
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )

    def test_syncs_public_and_personal_bundles_cleanly(self) -> None:
        # Pre-seed a plugin dir with runtime .in_use/ AND stale Claude artifacts
        stale_dir = self.dest / "guards"
        (stale_dir / ".in_use").mkdir(parents=True)
        (stale_dir / ".in_use" / "marker").write_text("keep", encoding="utf-8")
        (stale_dir / ".claude-plugin").mkdir()
        (stale_dir / ".claude-plugin" / "plugin.json").write_text("{}", encoding="utf-8")
        (stale_dir / "rules").mkdir()
        (stale_dir / "rules" / "guards.1.json").write_text("{}", encoding="utf-8")
        (stale_dir / "hooks").mkdir()
        (stale_dir / "hooks" / "hooks.json").write_text("{}", encoding="utf-8")

        done = self.run_sync("--include-personal", "--no-validate")
        self.assertEqual(done.returncode, 0, done.stderr)

        synced_names = sorted(p.name for p in self.dest.iterdir() if p.is_dir())
        self.assertEqual(len(synced_names), 16)  # 13 public (no starter) + 3 personal
        self.assertNotIn("starter", synced_names)
        for must_have in ("kit-router", "diff-adversary", "verify-harness", "attention-levels"):
            self.assertIn(must_have, synced_names)

        # .in_use preserved; stale Claude files cleaned up
        self.assertTrue((self.dest / "guards" / ".in_use" / "marker").is_file())
        self.assertFalse((self.dest / "guards" / ".claude-plugin").exists())
        self.assertFalse((self.dest / "guards" / "hooks").exists())
        self.assertFalse((self.dest / "guards" / "rules" / "guards.1.json").exists())

        # Rules written as AGENTS.md with @PLUGIN_ROOT@ substituted
        for plugin in ("rhino-owl", "attention-levels"):
            agents_md = (self.dest / plugin / "rules" / "AGENTS.md").read_text(encoding="utf-8")
            self.assertNotIn("@PLUGIN_ROOT@", agents_md)
            self.assertIn(str((self.dest / plugin).resolve()), agents_md)

        # rhino-owl ships Owl brief and synced agy_guard.py
        self.assertTrue((self.dest / "rhino-owl" / "brief" / "owl-brief.md").is_file())
        self.assertTrue((self.dest / "rhino-owl" / "scripts" / "agy_guard.py").is_file())

        # Agents converted to Antigravity YAML list without Claude model alias
        for agent in ("antagonist.md", "protagonist.md"):
            text = (self.dest / "antagonist-protagonist" / "agents" / agent).read_text(
                encoding="utf-8"
            )
            self.assertIn("tools: [read_file]", text)
            self.assertNotIn("model: sonnet", text)

        # Root hooks.json ONLY for the 4 runtime-hook plugins
        hooked = sorted(p.parent.name for p in self.dest.glob("*/hooks.json"))
        self.assertEqual(hooked, ["attention-levels", "git-guards", "guards", "turn-sound"])
        guards_hooks = json.loads((self.dest / "guards" / "hooks.json").read_text(encoding="utf-8"))
        matchers = [g["matcher"] for g in guards_hooks["guards"]["PreToolUse"]]
        self.assertEqual(matchers, ["invoke_subagent", "*"])

    def test_collision_check_fails_closed_before_writing(self) -> None:
        # Builtin plugin claims the same name "guards" under a different folder
        clash = self.builtin / "other-guards-dir"
        clash.mkdir()
        (clash / "plugin.json").write_text('{"name": "guards"}\n', encoding="utf-8")

        done = self.run_sync("--no-validate")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("collision", done.stderr)
        self.assertFalse(self.dest.exists())  # nothing written on collision

    def test_strict_validation_passes_when_agy_available(self) -> None:
        if shutil.which("agy") is None:
            # Verify converter helper directly when agy binary is absent (e.g. CI runners)
            mod = _load_sync()
            out = mod.convert_agent_markdown(
                "---\nname: a\ntools: Read, Grep\nmodel: sonnet\n---\nBody\n"
            )
            self.assertIn("tools: [read_file]", out)
            self.assertNotIn("model:", out)
            return
        done = self.run_sync("--include-personal")
        self.assertEqual(done.returncode, 0, done.stdout + "\n" + done.stderr)
        self.assertIn("validated 16 plugins", done.stdout)


if __name__ == "__main__":
    unittest.main()
