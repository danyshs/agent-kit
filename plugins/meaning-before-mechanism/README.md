# meaning-before-mechanism

Before Claude proposes a fix to a codebase with maintainers whose first review matters, it answers six questions: what the touched structure means (from source, not from how it's used), whether the values are a command or a record, what the owner's asserts say they believe, what the maintainer's first objection will be, what the green tests do NOT prove, and the one question that would kill the patch, answered before it ships.

    claude plugin install meaning-before-mechanism@agent-kit

## Parts

| Part | File | When it runs |
|---|---|---|
| Rule | `rules/meaning-before-mechanism.1.json` ([plain copy](../../rules/meaning-before-mechanism.md)) | In context from the start of every session: the trigger, and the six rules by name |
| Skill | `skills/meaning-before-mechanism/SKILL.md` | Claude reads it before writing or sending a patch to a project maintained by someone else: each rule in full, with the incident behind them |

Writes no files.

Pairs with [`fork-pr-check`](../fork-pr-check/README.md) for the fork workflow.

Back to the [plugin list](../../README.md#plugin-docs).
