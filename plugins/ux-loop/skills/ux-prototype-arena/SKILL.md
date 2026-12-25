---
name: ux-prototype-arena
version: "1.0.0"
description: Build 2-3 structurally distinct throwaway UI prototypes behind one switcher, screenshot and score them, and pick a base before production UI work.
---

# UX prototype arena

Explore the UI design space with rendered throwaway prototypes before committing production code to a major redesign or greenfield layout.

## When to use (and when to skip)

- **Use** for a major UI redesign, new primary navigation model, or unfamiliar interaction surface where a first guess would lock in the wrong structure.
- **Skip** for incremental polish, bug fixes, or hardening an existing screen (use `ux-audit-loop` instead).
- **Do not confuse with `rhino-owl`:** `rhino-owl` settles empirical runtime, OS, or API unknowns into `FACTS.md`; `ux-prototype-arena` settles visual and interaction layout forks through rendered prototypes.

## Phase A: Frame the decision and rubric

1. State the exact design decision the prototypes exist to settle (layout topology, navigation pattern, information density, or primary interaction flow). No clear decision means no arena.
2. Define 3-5 concrete gradeable rubric criteria tailored to this app (for example: tap count on top 2 user stories, 5-second visual hierarchy, compact/mobile fit, keyboard or controller reachability, visual restraint).
3. Keep the rubric separate from variant briefs if spawning parallel candidate subagents so candidates optimize for the user problem rather than gaming wording.

## Phase B: Build 2-3 structurally different throwaway variants

Build in an isolated scratch directory outside production source (for example `/tmp/ux-arena-<slug>/` or the session scratch folder):

- **Real structural contrast:** vary layout architecture and primary affordances across variants, not merely accent colors or corner radii.
- **Single switcher:** wire all variants behind one top-level switcher (tabs, buttons, or keypress) with each variant clearly labeled.
- **Speed over polish:** use vanilla HTML/CSS/JS or minimal isolated preview composables. No production framework plumbing, no abstractions, no unit tests.
- Respect `guards` launch caps if fanning out candidate generation to subagents; give each candidate its own output directory.

## Phase C: Render, inspect, and score

1. Capture rendered screenshots of every variant across at least two viewports (desktop and mobile, or phone portrait and landscape).
2. Inspect every rendered screenshot directly; never judge from code alone.
3. Score every variant criterion-by-criterion against the Phase A rubric (optionally running one read-only judge for blinded comparison).
4. Pick one base variant and list at most 1-2 specific elements worth grafting from losing variants. If all variants converge on one shape, state the consensus; if they diverge wildly, refine Phase A before building.

## Phase D: Present and wait for selection

Deliver:
- The rendered screenshots side by side and the scratch path, stating plainly that the prototypes are throwaway.
- A compact rubric and tradeoff table across variants.
- One clear recommendation: base variant, specific grafts, and what to drop.

Wait for the user's selection before starting production UI implementation. Once approved, build cleanly in production source and harden with `ux-audit-loop`.

---

## Maintainer notes (not part of the protocol)

Provenance: throwaway variant switcher and rubric-based base-plus-graft synthesis adapted in our own words from `cursor/plugins` `pstack` (`prototype`, `arena`, `Exhaust the Design Space`, MIT, read 2026-12-25); no files copied verbatim.
