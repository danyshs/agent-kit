# diff-adversary

Two zero-router skills that prove what a change does by running code instead of writing speculative review prose.

    claude plugin install diff-adversary@agent-kit

## Parts

| Part | File | When it runs |
|---|---|---|
| Skill | `skills/blast-radius/SKILL.md` | When checking what a small or risky diff could break beyond itself, and proving the one safety fact by running code |
| Skill | `skills/interrogate/SKILL.md` | When stress-testing a committed branch diff with an adversary that keeps only findings proven by an executable command |

Writes no tracked files (temporary repro scripts live in `/tmp` or a worktree).

Back to the [plugin list](../../README.md#plugin-docs).
