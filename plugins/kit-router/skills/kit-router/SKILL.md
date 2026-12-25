---
name: kit-router
version: "1.1.0"
description: Route an unstructured task to at most two installed agent-kit skills and run them.
disable-model-invocation: true
---

# Kit router

Map an unstructured task to the smallest set of **installed** `agent-kit` skills and run them.

## Rules

1. **Discover only from this session's context.** Inspect already-loaded `rule: <name>` lines and the session skill catalog. Never run shell commands or inspect Claude Code's plugin registry or install state (`installed_plugins.json`, `claude plugin list`). Never select, recommend, or simulate a skill absent from session context.
2. **Hard cap: at most 2 skills.** Select `0` skills for trivial or ordinary coding, or `1` primary skill plus at most `1` optional next-phase follow-up. Never stack extra skills defensively.
3. **Open before applying.** This file holds routing cues only, never target skill rules. Load the selected skill before applying its workflow.
4. **Pause before scaffolding or multi-agent harness runs.** If the primary skill's gate is **`confirm`**, print the route line and wait for confirmation before loading or running it. If **`proceed`**, print the route line, open the primary skill, and proceed.
5. **Route line & opening-line precedence.** When ≥1 skill is selected, print one line:
   `Kit route: <primary> [→ <follow-up>] (<short reason>)`
   If the loaded primary skill mandates a specific opening line, emit that line first and `Kit route:` on line 2. If `0` skills apply, print no `Kit route:` line and answer normally.
6. **Meta-questions do not execute.** If the user asked a question about which tools fit rather than asking for work, follow `../kit-help/SKILL.md` (advise only; zero edits, zero subagents).

## Route map

Column 2 lists exact skill directory names (`plugins/*/skills/<name>/`). Only route to a row whose skill is present in this session's context.

<!-- route-map:start -->
| Plain-English task signal | Skill | Optional follow-up (≤1) | Gate |
|---|---|---|---|
| Open-ended feature, module, API, or migration with >1 honest design (when EGM is exposed or confirmed in session) | `egm-helper` | `antagonist-protagonist` (only once a draft exists) | `proceed` |
| Review or approve an existing spec, plan, or risky rule change | `antagonist-protagonist` | — | `proceed` |
| Stubborn bug, flaky test, lint/type error, check/gate, or CLI/daemon ship | `debugging-discipline` | `single-evidence-ledger` (if cross-session) | `proceed` |
| Check whether a diff or PR is safe or breaks callers outside itself | `blast-radius` | — | `proceed` |
| Stress-test or try to break a committed branch diff | `interrogate` | — | `proceed` |
| Docs or source conflict on an empirical choice reading cannot settle | `rhino-owl` | `single-evidence-ledger` | `proceed` (prompts for launch-sheet and budget approval before running) |
| Patch or PR to a repo you do not own (upstream or fork) | `meaning-before-mechanism` | `blast-radius` (pre-PR) | `proceed` |
| Build a repeatable end-to-end app test harness (none in `.claude/skills/verify-*/`) | `create-verification-skill` | — | **`confirm`** (scaffolds repo harness files and launches the app) |
| Existing `.claude/skills/verify-*/` harness or feature map drifted | `maintain-verification-skill` | — | **`confirm`** (multi-agent audit and live app pass) |
| Audit or polish an existing UI against personas, platform standards, and live visual stress tests | `ux-audit-loop` | `create-verification-skill` (if no `verify-*` skill exists) | `proceed` |
| Major UI redesign or greenfield layout needing 2-3 rendered throwaway options before coding | `ux-prototype-arena` | `ux-audit-loop` (after user selects a base) | **`confirm`** (builds throwaway variants in scratch dir) |
| Broad research, multi-file sweep, or considering a sub-agent fan-out | `orchestration` | — | `proceed` (defers fan-out caps and budget confirmation to `guards` / `orchestration`) |
| Multi-session investigation or editing status, handoff, README, or `FACTS.md` | `single-evidence-ledger` | — | `proceed` |
| Explicit request for TigerStyle or one of its named rules | `tiger-style` | — | `proceed` only when explicitly requested; never auto-load uninvited (at most append `optional: /tiger-style` on high-stakes code or pre-push review) |
<!-- route-map:end -->

**Edge cases:**
- **Open-ended build without EGM:** External slash-only plugins like Google's `egm` may not appear in the model's skill catalog, and `egm-helper` does not check whether `egm` is installed. If EGM is absent or unconfirmed, draft a short plan first and run `antagonist-protagonist` only once that plan exists.
- **Unmapped session skills:** If a project-local `verify-*` skill or other skill in the session catalog fits better, read its description and route to it (`confirm` if it scaffolds files or spawns multi-agent runs).

## Close calls

- **`blast-radius` vs `interrogate` vs `tiger-style`:** `blast-radius` hunts breakage outside the diff and proves one safety fact; `interrogate` stress-tests a committed diff with runnable repros; `tiger-style` is opt-in strict coding/review discipline.
- **`rhino-owl` vs `orchestration`:** `rhino-owl` runs throwaway sandboxed prototypes for empirical unknowns; `orchestration` is the general ladder for deciding whether and how to delegate real work.
- **`egm-helper` vs `antagonist-protagonist`:** `egm-helper` wraps Google's EGM design-doc workflow; `antagonist-protagonist` runs the adversarial pre-approval gate with or without EGM.
- **`debugging-discipline` vs `single-evidence-ledger`:** `debugging-discipline` governs how you investigate and gate fixes; `single-evidence-ledger` governs where verified facts, hypotheses, and status claims live.
- **`ux-audit-loop` vs `ux-prototype-arena` vs `rhino-owl`:** `ux-audit-loop` hardens an existing UI across personas, standards, and stress viewports; `ux-prototype-arena` compares rendered throwaway layouts before a major redesign; `rhino-owl` settles runtime/API unknowns into `FACTS.md`.

---

## Maintainer notes (not part of the protocol)

- `lint.sh` parses column 2 between `<!-- route-map:start -->` and `<!-- route-map:end -->` and enforces exact set equality against every shipped skill under `plugins/*/skills/*/SKILL.md` excluding `kit-router` and `kit-help`. Keep column 2 to bare backticked skill directory names only.
- Provenance: slash-only task router + separate non-executing advisor split adapted in our own words for modular `agent-kit` plugins from `cursor/plugins` `pstack` (`poteto-mode` and `poteto-help`, MIT, read 2026-12-20); no files copied verbatim.
