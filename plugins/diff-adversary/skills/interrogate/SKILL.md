---
name: interrogate
version: "1.0.0"
description: Use to stress-test or try to break a committed branch diff or PR; an isolated agent keeps only findings proven by runnable repros.
---

# Interrogate

Stress-test a committed change so only findings proven by execution survive. Report verified failures; do not apply fixes during the pass.

## Scope and boundaries

- Target a **committed** branch diff (`git diff <base>...HEAD`) or an explicitly named file scope. If uncommitted edits exist, commit them to the branch first or keep repro scripts strictly in `/tmp` without mutating tracked files.
- Runs under Claude Code's normal `Agent` + `guards` session budget and bash sandbox (single-vendor, not an OS-sandboxed clean-room runner). Never route kept-code diffs into `rhino-owl`.

## Steps

1. **Restate intent first.** From the user's request, commit messages, and PR description, restate in your own words what problem the change solves and what behavior it promises. Ask the user if intent is ambiguous.
2. **Launch one isolated adversary.** Spawn a fresh `Agent` (isolated worktree when testing committed HEAD, or scratch scripts in `/tmp` only) with the diff scope, the restated intent, and this brief:
   > Try to break this change. Prove every finding with a real run against the actual code (failing test, minimal repro script, or command output showing wrong behavior). Report each finding with a title, exact command, literal output, and what the intent requires. Omit anything you did not run: no style, naming, structure, or hypothetical future risks. "No findings" is a valid result. Return findings in under 1,000 words without editing tracked files.
3. **Re-run to verify.** Independently execute every reported command yourself. Keep a finding ONLY if the command reproduces the failure and that failure violates the stated intent. Drop everything else and merge findings sharing one root cause.

## Output

- **Intent:** the restated behavior contract.
- **Verified findings:** per finding, the exact command, literal output, and how it breaks intent (or `"No verified findings"`).
- **Dropped:** count of dropped findings and why (did not reproduce, did not run, or outside stated intent).

---

## Maintainer notes (not part of the protocol)

Provenance: adapted in our own words for single-vendor Claude Code from `cursor/plugins` `pstack` (`interrogate` and `in-your-own-words`, MIT, read 2026-12-20); multi-vendor panel and dirty-worktree assumptions deliberately removed.
