# debugging-discipline

Nineteen debugging rules, each from a real mistake. The small-fix seven: exit code 0 doesn't prove a check passed, a partial win doesn't reset the change-tracks counter. The rest are for bugs that survive rebuilds: build a standalone replayer, treat your own probe as the first suspect, a proof expires with any edit, provenance of shipped components.

    claude plugin install debugging-discipline@agent-kit

## Parts

| Part | File | When it runs |
|---|---|---|
| Rule | `rules/debugging-discipline.1.json` ([plain copy](../../rules/debugging-discipline.md)) | In context from the start of every session: the seven small-fix titles, the trigger for reading the skill, and the twelve harder-bug titles |
| Skill | `skills/debugging-discipline/SKILL.md` | Claude reads it when it debugs, fixes a type error or warning, writes a check or stop condition, or hits a bug that has outlived three rebuild attempts: each rule in full, with its incident |

Writes no files.

Back to the [plugin list](../../README.md#plugin-docs).
