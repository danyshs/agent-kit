---
name: create-verification-skill
version: "1.1.0"
description: Use to build a repeatable end-to-end app test harness (.claude/skills/verify-<app>/) that launches, drives, and proves real UI, CLI, or service behavior.
---

# Create a verification skill

Generate `.claude/skills/verify-<app>/` so any cold-start agent can launch the real app, drive user-facing features without test-only shortcuts, capture proof, and clean up safely.

## 1. Interview the codebase first

Answer from source, scripts, and configs; ask the user only what cannot be observed:

- **Surface:** primary user interface (web UI, CLI/TUI, desktop, API, mobile, library) and secondary surfaces.
- **Run:** exact local startup command, env vars, ports, migrations, seed data, and auth. Fix or report a broken base build before generating.
- **Drive:** prefer existing harnesses first (Playwright, expect, PTY/tmux, HTTP endpoints); otherwise pick the simplest real driver for the surface.
- **Observe:** concrete proof artifacts (screenshots, ARIA snapshots, transcripts, HTTP bodies, exit codes, persisted DB/file state).
- **Isolate:** whether concurrent runs can isolate ports and data dirs. If not, explicitly refuse double-driving a shared instance.

## 2. Generate `.claude/skills/verify-<app>/SKILL.md`

Include valid YAML frontmatter (`name: verify-<app>`, concise `description` naming app and surface) and these grounded, placeholder-free sections:

- **Launch:** exact command reaching a *usable* state from an empty disposable data dir (including migrations/seeding; ready means usable, not merely port-open), plus teardown. For short-lived CLIs, build once and run each drive in its own isolated PTY/session.
- **Doctor:** one read-only health check confirming the expected process, build/revision, owned port/data dir, and auth before driving.
- **Drive:** concrete recipes using stable handles (ARIA roles/labels, data attributes, CLI flags, route paths) — never fragile pixel coordinates or tab counts.
- **Evidence:** where proof artifacts land and proof standards: exercise real user paths (not test-only setters), capture both action and resulting state plus side effects (files/rows/messages), and observe what any dry-run/test mode actually skips rather than trusting its flag name. For visual UI apps, require a repeatable **Visual Stress Matrix** (default viewport, compact/landscape, expanded/tablet, `200%` text scaling, and empty/error states), delete stale temp dumps (`rm -f`) before every capture, and optionally emit visual runs to `ceo-office record-journey` when installed.
- **Cleanup:** tear down only instances this run started (never `pkill` by generic process name). Proof artifacts MUST survive teardown at the named path.
- **Helpers:** any shipped helper script must be executable with exact invocation documented in `SKILL.md`.

## 3. Seed the feature map

Create `.claude/skills/verify-<app>/features/README.md` (index, baseline preconditions, driving & proof conventions) plus files for the top 3–5 user-facing features. Give each feature file four H2 sections in order: `Sub-features`, `How to get to it (user POV)`, `Driving it with <harness>`, and `Gotchas`. Never weaken a journey when seed data lacks a precondition; record the failure and document the gap in `Gotchas`.

## 4. Prove the skill end to end before handoff

Execute the generated skill once verbatim: Launch → Doctor → drive one mapped feature → capture evidence → Cleanup → confirm the proof artifact still exists after cleanup. Run cleanup after failed iterations too so broken attempts never strand processes or ports. List any setup step a stand-in environment performed that a real target will not. Point the user at `maintain-verification-skill` for keeping the map in sync.

---

## Maintainer notes (not part of the protocol)

Provenance: adapted in our own words for Claude Code from `cursor/plugins` `pstack` (`create-verification-skill`, MIT, read 2026-12-20); no files copied verbatim.
