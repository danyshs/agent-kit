---
name: blast-radius
version: "1.0.0"
description: Use when checking if a diff or PR is safe or breaks callers outside itself; inspect past grep and prove the safety fact by running code.
---

# Blast radius

Find what a change breaks outside its own diff before it ships. Listing callers from grep is not the job; finding breakage grep misses and proving the one fact safety rests on is.

## Do not trust your own writeup

A convincing writeup reads the same whether it is true or false. Climb this certainty ladder as far as is cheap for each safety-bearing fact, and state where you stopped:

1. **You said so.** Worthless on its own.
2. **You pointed at the line.** Real `file:line` or the pinned dependency's source.
3. **You walked the failure path.** Showed step-by-step why the bad state cannot reach.
4. **You ran it.** A small script or test importing the real code/dependency that fails loud if wrong.
5. **You reproduced it in the running app.**

## Steps

1. **Read the change.** Inspect the diff, commits, and PR: every added, changed, or deleted symbol, including implicit behavior changes the diff does not spell out.
2. **Isolate the one safety fact.** Most risky-looking changes are safe because of a single invariant (e.g. "this call only evicts dead entries and runs no side effects"). Name that fact and focus proof effort there rather than listing twenty maybes.
3. **Look where grep stops.** Read pinned dependency source and any local patches. Trace lifecycle and async timing (teardown, unmount, microtasks, shutdown). Follow non-symbol couplings: wire JSON, DB columns, binary/ABI layouts, another language reading the same bytes, feature flags, and callers three hops downstream.
4. **Separate confirmed risks from cleared checks.** Cite a real `file:line` (a search returning zero hits is still evidence); never invent a caller or API. Give each confirmed risk realistic likelihood and impact.
5. **Prove the one fact.** Write a minimal script or test (under `/tmp` or the project's test suite) that exercises the real code, run it, and paste literal command and output. If you cannot reach rung 4 or 5, mark the fact `unproven` and state why.

## Output

- **What changed:** concise behavior summary, including non-obvious effects.
- **The one safety fact:** stated plainly, ladder rung reached (1–5), and pasted proof (or `unproven`).
- **Confirmed risks:** failure mechanism, `file:line`, likelihood/impact, and repro proof.
- **Cleared:** what you checked and why it is safe.
- **Before merge:** cheapest test or repro that catches the highest real risk.

---

## Maintainer notes (not part of the protocol)

Provenance: adapted in our own words for Claude Code from `cursor/plugins` `pstack` (`blast-radius`, MIT, read 2026-12-20); no files copied verbatim.
