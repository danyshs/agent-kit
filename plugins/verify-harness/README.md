# verify-harness

Generate and maintain a project-local verification skill (`.claude/skills/verify-<app>/`) that drives the real application the way a user does and captures durable proof artifacts.

    claude plugin install verify-harness@agent-kit

## Parts

| Part | File | When it runs |
|---|---|---|
| Skill | `skills/create-verification-skill/SKILL.md` | When a repo has no scripted way to launch, drive, and prove real UI/CLI/service behavior |
| Skill | `skills/maintain-verification-skill/SKILL.md` | When an existing `verify-<app>` skill or its feature map has drifted from the codebase |

Writes `.claude/skills/verify-<app>/` inside the target project when invoked.

Back to the [plugin list](../../README.md#plugin-docs).
