# ux-loop

Closed-loop UI/UX auditing and throwaway design-space prototyping with deterministic contrast, static slop, and screenshot gates.

    claude plugin install ux-loop@agent-kit

## Parts

| Part | File | When it runs |
|---|---|---|
| Skill | `skills/ux-audit-loop/SKILL.md` | Multi-pass UI audit alternating domain personas, platform standards, slop subtraction, and live multi-viewport visual verification |
| Skill | `skills/ux-prototype-arena/SKILL.md` | Before a major UI redesign or greenfield layout: build 2-3 throwaway variants behind one switcher, screenshot and score them, then pick a base |
| Script | `scripts/ux_static_gate.py` | Deterministic WCAG 2.2 contrast math, static UI slop/clipping scan, and PNG screenshot integrity/diff gate (stdlib only, Python 3.9+) |

Zero always-on rule words. Pairs with `verify-harness` for driving live apps and composes cleanly with external aesthetic filters (such as `antislop`) when installed.

Writes no tracked files by default (keep `.ux-corpus/` and `ux-decisions.tsv` excluded via `.git/info/exclude` or scratch paths).

Back to the [plugin list](../../README.md#plugin-docs).
