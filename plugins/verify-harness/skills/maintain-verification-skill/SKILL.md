---
name: maintain-verification-skill
version: "1.0.0"
description: Use when .claude/skills/verify-<app>/ or its feature map drifted; update via batched source checks and one live pass without editing product code.
---

# Maintain a verification skill

Keep `.claude/skills/verify-<app>/` honest as the application evolves. Cover every mapped feature from source and exercise every feature live.

## Outcomes and edit scope

Report exactly one outcome: **clean** (all features covered, no drift), **changed** (verified corrections ready to commit), or **blocked** (name the exact blocker).

Edit ONLY the verification skill directory (its `SKILL.md`, `features/`, and its own helper scripts). Never edit product code during this pass: a broken app behavior is a product regression to report, not doc drift to paper over.

## Steps

1. **Locate target.** Find `.claude/skills/verify-*/` (or the skill the user named). If multiple match, ask which one; if none exist, stop and point at `create-verification-skill`.
2. **Index hygiene.** Compare `features/README.md` against sibling feature files; fix missing, dead, or duplicate entries.
3. **Batched source wave.** Fan out read-only subagents (one per feature file, **batched to at most 4 concurrent launches per wave** to respect `guards`' launch cap). Because Claude Code's `Explore` retains `Bash`, instruct every worker `"do not edit files"` and verify `git status` is unchanged after each wave. Each worker returns: feature summary, source entry points, cited doc drift (or none), and one concise live recipe.
4. **Reconcile.** Merge overlapping live recipes into minimal app states, spot-check cited drift, and sweep recent git churn for unmapped user-facing surfaces (requiring concrete source paths).
5. **Serial live pass.** Required even when source looks clean. The main agent owns all driving following the skill's Launch model, holding three invariants throughout:
   - Run **Doctor** before the first drive, on every fresh session, and after any failure; reset or relaunch on wedged UI state rather than hoping.
   - Verify captured proof artifacts survive cleanup at their named location.
   - Clean up failed-iteration residue so nothing outlives the run; re-drive any harness fix live before final teardown.
   Mark an unreachable feature `verified-unreachable` only with the concrete unmet prerequisite (auth, OS, external state) and attempted route; missing prerequisite documentation in the map is drift.
6. **Triage and report.** Fix doc drift and harness gaps (keeping helper scripts executable and documented); log product regressions separately without touching product code. Re-read every changed file before handing back coverage counts, unreachable prerequisites, confirmed drift, and outcome.

---

## Maintainer notes (not part of the protocol)

Provenance: adapted in our own words for Claude Code and `guards`' 4-launch cap from `cursor/plugins` `pstack` (`maintain-verification-skill`, MIT, read 2026-12-20); no files copied verbatim.
