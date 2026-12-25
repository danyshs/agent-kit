#!/usr/bin/env python3
"""Deterministic static and visual-capture gate for ux-loop.

Subcommands:
  contrast     Check WCAG 2.2 relative luminance contrast ratios from a JSON spec.
  scan         Scan UI source files for em dashes, hype buzzwords, unellipsized
               single-line truncation, and optional custom forbidden regexes.
  screenshots  Validate PNG headers/dimensions and compare before/after capture dirs.

Standard library only (Python 3.9+). Every subcommand fails closed when its input
scope is empty so a misconfigured glob or empty spec cannot pass silently.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import struct
import sys
from collections.abc import Sequence
from pathlib import Path
from typing import cast

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
MIN_PNG_BYTES = 67  # minimal valid 1x1 PNG is 67 bytes
HEX_COLOR_RE = re.compile(r"^#?([0-9a-fA-F]{6})$")
BUZZWORD_RE = re.compile(
    r"\b("
    r"Next[- ]Generation|Revolutionary|Game[- ]Changing|"
    r"Cutting[- ]Edge|Effortless|Best[- ]in[- ]Class"
    r")\b",
    re.IGNORECASE,
)
MAX_LINES_ONE_RE = re.compile(r"\bmaxLines\s*=\s*1\b")
OVERFLOW_RE = re.compile(r"\b(overflow|TextOverflow)\b")
DEFAULT_SCAN_EXTS = (".kt", ".tsx", ".jsx", ".ts", ".css", ".html", ".xml", ".swift")
SKIP_DIRS = {".git", "build", "dist", "node_modules", "target", ".gradle", ".cxx", "__pycache__"}


def parse_hex_rgb(raw: str) -> tuple[int, int, int]:
    match = HEX_COLOR_RE.fullmatch(raw.strip())
    if match is None:
        raise ValueError(f"invalid #RRGGBB color: {raw!r}")
    digits = match.group(1)
    return int(digits[0:2], 16), int(digits[2:4], 16), int(digits[4:6], 16)


def blend_over(
    fg: tuple[int, int, int], bg: tuple[int, int, int], alpha: float
) -> tuple[float, float, float]:
    if not (0.0 <= alpha <= 1.0):
        raise ValueError(f"alpha must be in [0.0, 1.0], got {alpha}")
    inv = 1.0 - alpha
    return (
        fg[0] * alpha + bg[0] * inv,
        fg[1] * alpha + bg[1] * inv,
        fg[2] * alpha + bg[2] * inv,
    )


def _srgb_channel_to_linear(channel_255: float) -> float:
    srgb = channel_255 / 255.0
    if srgb <= 0.04045:
        return srgb / 12.92
    return float(((srgb + 0.055) / 1.055) ** 2.4)


def relative_luminance(rgb: tuple[float, float, float]) -> float:
    r = _srgb_channel_to_linear(rgb[0])
    g = _srgb_channel_to_linear(rgb[1])
    b = _srgb_channel_to_linear(rgb[2])
    return 0.2126 * r + 0.7152 * g + 0.0722 * b


def contrast_ratio(fg_hex: str, bg_hex: str, fg_alpha: float = 1.0) -> float:
    bg_rgb = parse_hex_rgb(bg_hex)
    fg_rgb = parse_hex_rgb(fg_hex)
    eff_fg = blend_over(fg_rgb, bg_rgb, fg_alpha)
    l_fg = relative_luminance(eff_fg)
    l_bg = relative_luminance((float(bg_rgb[0]), float(bg_rgb[1]), float(bg_rgb[2])))
    hi = max(l_fg, l_bg)
    lo = min(l_fg, l_bg)
    return (hi + 0.05) / (lo + 0.05)


def run_contrast(spec_path: Path) -> int:
    try:
        raw_obj: object = json.loads(spec_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        print(f"contrast: FAIL reading {spec_path}: {exc}", file=sys.stderr)
        return 1

    if not isinstance(raw_obj, dict):
        print("contrast: FAIL spec root must be a JSON object", file=sys.stderr)
        return 1
    root = cast("dict[str, object]", raw_obj)
    raw_pairs = root.get("pairs")
    if not isinstance(raw_pairs, list) or not raw_pairs:
        print("contrast: FAIL spec must define a non-empty 'pairs' list", file=sys.stderr)
        return 1

    failures = 0
    checked = 0
    for idx, entry in enumerate(cast("list[object]", raw_pairs)):
        if not isinstance(entry, dict):
            print(f"contrast: FAIL pair[{idx}] is not an object", file=sys.stderr)
            failures += 1
            continue
        item = cast("dict[str, object]", entry)
        name = item.get("name")
        fg = item.get("fg")
        bg = item.get("bg")
        min_ratio_raw = item.get("min_ratio", 4.5)
        alpha_raw = item.get("fg_alpha", 1.0)
        if not isinstance(name, str) or not isinstance(fg, str) or not isinstance(bg, str):
            print(f"contrast: FAIL pair[{idx}] requires string name, fg, bg", file=sys.stderr)
            failures += 1
            continue
        if not isinstance(min_ratio_raw, (int, float)) or isinstance(min_ratio_raw, bool):
            print(f"contrast: FAIL pair[{idx}] invalid min_ratio", file=sys.stderr)
            failures += 1
            continue
        if not isinstance(alpha_raw, (int, float)) or isinstance(alpha_raw, bool):
            print(f"contrast: FAIL pair[{idx}] invalid fg_alpha", file=sys.stderr)
            failures += 1
            continue
        try:
            ratio = contrast_ratio(fg, bg, float(alpha_raw))
        except ValueError as exc:
            print(f"contrast: FAIL {name}: {exc}", file=sys.stderr)
            failures += 1
            continue
        checked += 1
        req = float(min_ratio_raw)
        verdict = "PASS" if ratio >= req else "FAIL"
        print(f"{verdict} {ratio:5.2f}:1 (min {req:.1f}:1) {name}")
        if ratio < req:
            failures += 1

    print(f"contrast: checked={checked} failures={failures}")
    return 1 if failures > 0 or checked == 0 else 0


def _collect_scan_files(targets: Sequence[Path], exts: set[str]) -> list[Path]:
    found: list[Path] = []
    for target in targets:
        if target.is_file():
            if not exts or target.suffix.lower() in exts:
                found.append(target)
        elif target.is_dir():
            for path in sorted(target.rglob("*")):
                if any(part in SKIP_DIRS for part in path.parts):
                    continue
                if path.is_file() and (not exts or path.suffix.lower() in exts):
                    found.append(path)
    return sorted(set(found))


def _parse_forbid_rules(raw_rules: Sequence[str]) -> list[tuple[str, re.Pattern[str]]]:
    compiled: list[tuple[str, re.Pattern[str]]] = []
    for spec in raw_rules:
        if "=" not in spec:
            raise ValueError(f"--forbid must be LABEL=REGEX, got {spec!r}")
        label, pattern = spec.split("=", 1)
        label = label.strip()
        if not label or not pattern:
            raise ValueError(f"--forbid requires non-empty label and regex: {spec!r}")
        compiled.append((label, re.compile(pattern)))
    return compiled


def run_scan(
    targets: Sequence[Path],
    exts: Sequence[str],
    allow_em_dash: bool,
    forbid_specs: Sequence[str],
) -> int:
    try:
        custom_rules = _parse_forbid_rules(forbid_specs)
    except (ValueError, re.error) as exc:
        print(f"scan: FAIL invalid --forbid rule: {exc}", file=sys.stderr)
        return 1

    ext_set = {e.lower() if e.startswith(".") else f".{e.lower()}" for e in exts if e.strip()}
    files = _collect_scan_files(targets, ext_set)
    if not files:
        print("scan: FAIL matched 0 files (check paths or --ext)", file=sys.stderr)
        return 1

    counts: dict[str, int] = {
        "em-dash": 0,
        "hype-buzzword": 0,
        "unellipsized-single-line": 0,
    }
    for label, _ in custom_rules:
        counts.setdefault(label, 0)

    findings: list[str] = []
    for path in files:
        try:
            lines = path.read_text(encoding="utf-8").splitlines()
        except (OSError, UnicodeDecodeError) as exc:
            findings.append(f"read-error {path}: {exc}")
            continue
        for idx, line in enumerate(lines):
            lineno = idx + 1
            if not allow_em_dash and "\u2014" in line:
                counts["em-dash"] += 1
                findings.append(f"em-dash {path}:{lineno}: {line.strip()[:80]}")
            if BUZZWORD_RE.search(line):
                counts["hype-buzzword"] += 1
                findings.append(f"hype-buzzword {path}:{lineno}: {line.strip()[:80]}")
            if MAX_LINES_ONE_RE.search(line):
                window = "\n".join(lines[max(0, idx - 2) : min(len(lines), idx + 4)])
                if not OVERFLOW_RE.search(window):
                    counts["unellipsized-single-line"] += 1
                    findings.append(
                        f"unellipsized-single-line {path}:{lineno}: {line.strip()[:80]}"
                    )
            for label, regex in custom_rules:
                if regex.search(line):
                    counts[label] += 1
                    findings.append(f"{label} {path}:{lineno}: {line.strip()[:80]}")

    for msg in findings:
        print(f"FAIL {msg}")
    summary = " ".join(f"{k}={v}" for k, v in counts.items())
    print(f"scan: files={len(files)} findings={len(findings)} {summary}")
    return 1 if findings else 0


def read_png_info(path: Path) -> tuple[int, int, int, str]:
    data = path.read_bytes()
    if len(data) < MIN_PNG_BYTES:
        raise ValueError(f"truncated PNG ({len(data)} bytes)")
    if not data.startswith(PNG_SIGNATURE):
        raise ValueError("missing PNG signature")
    chunk_len, chunk_type = struct.unpack(">I4s", data[8:16])
    if chunk_type != b"IHDR" or chunk_len != 13:
        raise ValueError(f"unexpected first chunk {chunk_type!r} len={chunk_len}")
    width, height = struct.unpack(">II", data[16:24])
    if width <= 0 or height <= 0:
        raise ValueError(f"invalid PNG dimensions {width}x{height}")
    digest = hashlib.sha256(data).hexdigest()
    return width, height, len(data), digest


def run_screenshots(
    single_dir: Path | None,
    before_dir: Path | None,
    after_dir: Path | None,
    min_count: int,
    require_changed: bool,
) -> int:
    if single_dir is not None and (before_dir is not None or after_dir is not None):
        print("screenshots: FAIL pass either --dir OR --before/--after, not both", file=sys.stderr)
        return 1

    if single_dir is not None:
        pngs = sorted(single_dir.glob("*.png")) if single_dir.is_dir() else []
        if len(pngs) < max(1, min_count):
            print(
                f"screenshots: FAIL found {len(pngs)} PNG(s) in {single_dir} "
                f"(required >= {max(1, min_count)})",
                file=sys.stderr,
            )
            return 1
        failures = 0
        for png in pngs:
            try:
                w, h, size, digest = read_png_info(png)
                print(f"PASS {png.name} {w}x{h} {size}B sha256={digest[:12]}")
            except (OSError, ValueError) as exc:
                print(f"FAIL {png.name}: {exc}")
                failures += 1
        print(f"screenshots: checked={len(pngs)} failures={failures}")
        return 1 if failures else 0

    if before_dir is None or after_dir is None:
        print("screenshots: FAIL require --dir or both --before and --after", file=sys.stderr)
        return 1

    before_map = (
        {p.name: p for p in sorted(before_dir.glob("*.png"))} if before_dir.is_dir() else {}
    )
    after_map = {p.name: p for p in sorted(after_dir.glob("*.png"))} if after_dir.is_dir() else {}
    all_names = sorted(set(before_map) | set(after_map))
    if len(all_names) < max(1, min_count):
        print(
            f"screenshots: FAIL matched {len(all_names)} PNG(s) (required >= {max(1, min_count)})",
            file=sys.stderr,
        )
        return 1

    failures = 0
    changed = 0
    identical = 0
    for name in all_names:
        if name not in before_map:
            print(f"FAIL {name}: missing in before dir {before_dir}")
            failures += 1
            continue
        if name not in after_map:
            print(f"FAIL {name}: missing in after dir {after_dir}")
            failures += 1
            continue
        try:
            bw, bh, _, bd = read_png_info(before_map[name])
            aw, ah, asz, ad = read_png_info(after_map[name])
        except (OSError, ValueError) as exc:
            print(f"FAIL {name}: {exc}")
            failures += 1
            continue
        state = "CHANGED" if bd != ad else "IDENTICAL"
        if state == "CHANGED":
            changed += 1
        else:
            identical += 1
        verdict = "FAIL" if (require_changed and state == "IDENTICAL") else "PASS"
        if verdict == "FAIL":
            failures += 1
        print(f"{verdict} {name} before={bw}x{bh} after={aw}x{ah} ({asz}B) {state}")

    print(
        f"screenshots: pairs={len(all_names)} changed={changed} "
        f"identical={identical} failures={failures}"
    )
    return 1 if failures else 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Deterministic static and visual gate for ux-loop")
    sub = parser.add_subparsers(dest="command", required=True)

    p_contrast = sub.add_parser("contrast", help="Check WCAG 2.2 contrast ratios from a JSON spec")
    p_contrast.add_argument("--spec", type=Path, required=True, help="JSON file with 'pairs' list")

    p_scan = sub.add_parser("scan", help="Scan UI source files for static slop/clipping defects")
    p_scan.add_argument("paths", nargs="+", type=Path, help="Files or directories to scan")
    p_scan.add_argument(
        "--ext",
        default=",".join(DEFAULT_SCAN_EXTS),
        help="Comma-separated file extensions to include",
    )
    p_scan.add_argument(
        "--allow-em-dash",
        action="store_true",
        help="Do not flag U+2014 em dashes",
    )
    p_scan.add_argument(
        "--forbid",
        action="append",
        default=[],
        help="Additional forbidden pattern as LABEL=REGEX (repeatable)",
    )

    p_shots = sub.add_parser("screenshots", help="Validate PNG captures and before/after pairs")
    p_shots.add_argument("--dir", type=Path, default=None, help="Single capture directory")
    p_shots.add_argument("--before", type=Path, default=None, help="Before-change PNG directory")
    p_shots.add_argument("--after", type=Path, default=None, help="After-change PNG directory")
    p_shots.add_argument("--min-count", type=int, default=1, help="Minimum PNGs required")
    p_shots.add_argument(
        "--require-changed",
        action="store_true",
        help="Fail if any before/after PNG pair has identical bytes",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "contrast":
        return run_contrast(cast(Path, args.spec))
    if args.command == "scan":
        exts = [e.strip() for e in cast(str, args.ext).split(",") if e.strip()]
        return run_scan(
            cast("list[Path]", args.paths),
            exts,
            bool(args.allow_em_dash),
            cast("list[str]", args.forbid),
        )
    if args.command == "screenshots":
        return run_screenshots(
            cast("Path | None", args.dir),
            cast("Path | None", args.before),
            cast("Path | None", args.after),
            int(args.min_count),
            bool(args.require_changed),
        )
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
