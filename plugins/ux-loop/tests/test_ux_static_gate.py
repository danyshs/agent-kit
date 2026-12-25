"""Unit tests for plugins/ux-loop/scripts/ux_static_gate.py."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import struct
import sys
import tempfile
import unittest
import zlib
from collections.abc import Sequence
from pathlib import Path
from typing import Protocol, cast

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "ux_static_gate.py"


class _GateModule(Protocol):
    def contrast_ratio(self, fg_hex: str, bg_hex: str, fg_alpha: float = 1.0) -> float: ...
    def main(self, argv: Sequence[str] | None = None) -> int: ...


def _load_gate() -> _GateModule:
    loader = importlib.machinery.SourceFileLoader("ux_static_gate_under_test", str(SCRIPT))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    loader.exec_module(module)
    return cast(_GateModule, module)


gate = _load_gate()


def _make_png(width: int, height: int, rgb: tuple[int, int, int]) -> bytes:
    """Create a valid minimal RGB PNG with exact dimensions and solid color."""

    def chunk(tag: bytes, payload: bytes) -> bytes:
        crc = zlib.crc32(tag + payload) & 0xFFFFFFFF
        return struct.pack(">I", len(payload)) + tag + payload + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    row = b"\x00" + bytes(rgb) * width
    raw = row * height
    idat = zlib.compress(raw)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


class UxStaticGateTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_contrast_math_and_alpha_compositing(self) -> None:
        self.assertAlmostEqual(gate.contrast_ratio("#FFFFFF", "#000000"), 21.0, places=2)
        self.assertAlmostEqual(gate.contrast_ratio("#EDF2F7", "#0B111A"), 16.81, places=2)
        self.assertAlmostEqual(gate.contrast_ratio("#607FA3", "#19202A"), 3.95, places=2)
        # White at 25% alpha on black equals #404040 on #000000 (~2.02:1, fails WCAG AA)
        self.assertLess(gate.contrast_ratio("#FFFFFF", "#000000", fg_alpha=0.25), 2.1)

    def test_contrast_cli_pass_fail_and_empty_spec(self) -> None:
        good = self.root / "good.json"
        good.write_text(
            json.dumps(
                {
                    "pairs": [
                        {"name": "body", "fg": "#EDF2F7", "bg": "#0B111A", "min_ratio": 4.5},
                        {"name": "outline", "fg": "#607FA3", "bg": "#19202A", "min_ratio": 3.0},
                    ]
                }
            ),
            encoding="utf-8",
        )
        self.assertEqual(gate.main(["contrast", "--spec", str(good)]), 0)

        bad = self.root / "bad.json"
        bad.write_text(
            json.dumps(
                {
                    "pairs": [
                        {
                            "name": "faint_hint",
                            "fg": "#FFFFFF",
                            "bg": "#000000",
                            "fg_alpha": 0.25,
                            "min_ratio": 4.5,
                        }
                    ]
                }
            ),
            encoding="utf-8",
        )
        self.assertEqual(gate.main(["contrast", "--spec", str(bad)]), 1)

        empty = self.root / "empty.json"
        empty.write_text('{"pairs": []}', encoding="utf-8")
        self.assertEqual(gate.main(["contrast", "--spec", str(empty)]), 1)

    def test_scan_catches_slop_clipping_and_custom_rules(self) -> None:
        clean = self.root / "Clean.kt"
        clean.write_text(
            'Text(\n    text = "Play",\n    maxLines = 1,\n'
            "    overflow = TextOverflow.Ellipsis,\n)\n",
            encoding="utf-8",
        )
        self.assertEqual(gate.main(["scan", str(clean)]), 0)

        dirty = self.root / "Dirty.kt"
        dirty.write_text(
            'val slogan = "Revolutionary \u2014 experience"\n'
            'Text(\n    text = "Title",\n    maxLines = 1,\n)\n'
            "val m = windowManager.maximumWindowMetrics\n",
            encoding="utf-8",
        )
        self.assertEqual(
            gate.main(
                [
                    "scan",
                    str(dirty),
                    "--forbid",
                    "deprecated-metrics=maximumWindowMetrics",
                ]
            ),
            1,
        )

        # Fail closed when glob matches zero files
        empty_dir = self.root / "empty"
        empty_dir.mkdir()
        self.assertEqual(gate.main(["scan", str(empty_dir)]), 1)

    def test_screenshots_single_and_pair_modes(self) -> None:
        before = self.root / "before"
        after = self.root / "after"
        before.mkdir()
        after.mkdir()
        (before / "01_home.png").write_bytes(_make_png(411, 914, (11, 17, 26)))
        (after / "01_home.png").write_bytes(_make_png(411, 914, (20, 30, 43)))

        self.assertEqual(gate.main(["screenshots", "--dir", str(after), "--min-count", "1"]), 0)
        self.assertEqual(
            gate.main(
                [
                    "screenshots",
                    "--before",
                    str(before),
                    "--after",
                    str(after),
                    "--require-changed",
                ]
            ),
            0,
        )

        # Identical pair fails under --require-changed
        (after / "01_home.png").write_bytes((before / "01_home.png").read_bytes())
        self.assertEqual(
            gate.main(
                [
                    "screenshots",
                    "--before",
                    str(before),
                    "--after",
                    str(after),
                    "--require-changed",
                ]
            ),
            1,
        )

        # Missing after file fails
        (before / "02_settings.png").write_bytes(_make_png(914, 411, (1, 2, 3)))
        self.assertEqual(
            gate.main(["screenshots", "--before", str(before), "--after", str(after)]),
            1,
        )

        # Corrupted PNG fails
        bad_dir = self.root / "bad_png"
        bad_dir.mkdir()
        (bad_dir / "broken.png").write_bytes(b"not a png file at all")
        self.assertEqual(gate.main(["screenshots", "--dir", str(bad_dir)]), 1)


if __name__ == "__main__":
    unittest.main()
