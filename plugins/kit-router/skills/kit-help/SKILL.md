---
name: kit-help
version: "1.0.0"
description: Use when asked which agent-kit tools fit a task or how to approach one with the kit; recommend skills and one prompt without running.
---

# Kit help

Answer questions about which installed `agent-kit` skills fit a problem, clarify close calls, and draft one ready-to-send prompt.

## Non-negotiables

- **Do not execute the task.** Make zero file edits, run zero repo-mutating commands, and launch zero subagents. The user asked how to approach the task; let them send the prompt.
- **Installed skills only.** Inspect already-loaded `rule: <name>` lines and the session skill catalog, then read the sibling route map at `../kit-router/SKILL.md` (the single home for the routing table and close-call notes). Never run shell commands or inspect Claude Code's plugin registry, and never recommend a skill absent from this session's context.
- **Hard cap: at most 2 skills.** Recommend the smallest matching set (`1` primary plus at most `1` optional follow-up), or say no special kit skill is needed if the task is ordinary coding.
- **Honor `tiger-style`'s opt-in boundary.** Suggest `/tiger-style` as an optional choice when high-stakes code or a hard pre-push review is in scope; do not tell the user it fires automatically on generic review.

## Reply format

Keep it short and actionable:

1. **Recommended route:** `1`–`2` installed skill names (or *"none needed"*), with a one-line reason per skill.
2. **Close call (only when relevant):** one line distinguishing the nearest alternative from `../kit-router/SKILL.md`.
3. **Prompt to send:** one concise copy-pastable prompt in a fenced code block (using `/kit-router` when combining two skills or leaving the user's plain-English prompt when a single trigger handles it).

---

## Maintainer notes (not part of the protocol)

- Stays model-invocable so plain-English meta-questions ("which agent-kit tools fit this?") load read-only advice automatically, while `/kit-router` stays `disable-model-invocation: true` to prevent uninvited execution.
- Provenance: non-executing advisor contract adapted in our own words from `cursor/plugins` `pstack` (`poteto-help`, MIT, read 2026-12-20); no files copied verbatim.
