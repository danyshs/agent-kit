---
name: ux-audit-loop
version: "1.0.0"
description: Run a multi-pass UI/UX audit loop alternating domain personas, platform standards, slop subtraction, and live multi-viewport and 200%-font visual verification.
---

# UX audit loop

Improve a real user interface in bounded passes until domain personas, platform accessibility standards, and rendered pixels across stress viewports all agree.

## Scope and composition

- **Drive through existing tooling.** If the repo has `.claude/skills/verify-<app>/` (from `verify-harness`), launch and capture through it. Otherwise use the surface's native runner (Playwright, ADB/AVD, Compose Preview, desktop runner).
- **Do not duplicate aesthetic filters.** If `antislop` or a project `DESIGN.md` is active, run its gate as the final check rather than rewriting its rules.
- **Keep working notes untracked.** Store downloaded spec corpora (`.ux-corpus/`), screenshot captures, and `ux-decisions.tsv` in scratch paths or `.git/info/exclude`.

## Phase 0: Freeze the stress matrix and baseline

Before editing UI code, define one repeatable capture matrix covering the failure modes default previews miss:

1. **Primary viewport:** standard desktop (`1440px`) or phone portrait (`390-412dp`).
2. **Compact / inverted viewport:** mobile width (`390px`) or phone landscape (`< 480dp` height).
3. **Expanded viewport:** tablet, foldable unfolded, or split-screen (`>= 840dp`).
4. **Accessibility stress:** `200%` text scaling (`font_scale = 2.0` or `200%` browser zoom), keyboard or D-pad focus visibility, and screen-reader traversal.
5. **Non-happy states:** empty, loading, error, and disabled states.

Capture baseline screenshots before any edit. Delete stale temp dumps (`rm -f`) before each capture so old state cannot masquerade as fresh output.

**Anti-shortcut rule:** never weaken a stress cell, shorten real copy, drop `200%` text scaling, or edit a baseline to make a screen pass.

## Phase 1: Parallel read-only grounding

Launch two read-only subagents in parallel (bounded by `guards`):

1. **Standards Cross-Auditor:** inspect the UI source against authoritative platform specs (WCAG 2.2 / WCAG2ICT plus Android Core & Adaptive Quality, Apple HIG, or Web ARIA as applicable; cache fetched reference docs under untracked `.ux-corpus/` when needed). Return prioritized P0/P1/P2 findings citing both exact spec clauses and exact source `file:line`.
2. **Domain Persona Researcher:** create 6-10 distinct user archetypes grounded in the competitor apps real users already know. For each persona, report their prior-app muscle memory, top 2 user stories with current vs target tap/keystroke counts, exact `file:line` friction points, and one small high-impact fix. Reject generic marketing personas.

## Phase 2: Bounded alternating loop (2-3 passes)

Track each pass in a gitignored `ux-decisions.tsv` (`loop`, `source`, `defect`, `fix`, `gate`, `verdict`):

- **Loop 1 (Subtract + P0 blockers):** cut dead chrome, filler copy, redundant headings, nested cards, and metadata badges first; then fix P0 accessibility traps, missing focus rings, non-text contrast (`< 3:1` SC 1.4.11 / SC 2.4.13), `200%` clipping, and config-change state loss.
- **Loop 2 (Persona ergonomics + standards alignment):** cut tap counts on top user stories, add keyboard/gamepad parity, cap readable line lengths (`45-75` chars / `<= 680dp`), persist user preferences, isolate network/image I/O off the UI thread, and confirm destructive actions.
- **Loop 3 (Frozen matrix + mandatory pixel inspection):** rebuild and execute the full frozen stress matrix, then inspect every rendered screenshot via image read. Unit tests, linters, and contrast math never substitute for reading the pixels. Fix every visual defect the pixels reveal (mid-word wraps, raw enum/decimal leaks, text colliding with artwork, clipped controls) and re-capture until a clean pass renders zero visual defects.

## Phase 3: Mechanical verification gate

Run `python3 <plugin-root>/scripts/ux_static_gate.py` alongside the project's build, tests, and linter:

- `contrast --spec <palette.json>` for exact WCAG 2.2 text (`>= 4.5:1`), UI outline (`>= 3.0:1`), and focus-ring (`>= 3.0:1`) ratios.
- `scan <ui-paths...>` for em dashes, marketing buzzwords, unellipsized `maxLines = 1`, and project-specific forbidden patterns.
- `screenshots --before <dir> --after <dir>` to verify valid non-empty PNG dimensions and confirm fresh captures exist for every stress cell.

## Output

Report:
- Persona table: archetype, top story before vs after tap count, and key change.
- Loop log: defects caught per pass (separating standards/persona findings from pixel-caught defects).
- Verified screenshots across the stress matrix and exact `ux_static_gate.py` / build / test outputs.
- Open design decisions that require user direction (such as brand icons or one-way UX choices).

---

## Maintainer notes (not part of the protocol)

Provenance: iterative hillclimb log, frozen visual matrix, and anti-shortcut structure adapted in our own words from `cursor/plugins` `pstack` (`hillclimb`, `visual-parity`, `Experience First`, `Subtract Before You Add`, `Prove It Works`, MIT, read 2026-12-25); no files copied verbatim.
