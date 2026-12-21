# kit-router

One entry point for `agent-kit` when you don't want to remember which of the installed skills fit a task: `/kit-router` triages an unstructured prompt into at most two installed skills and runs them, and `kit-help` (automatic on meta-questions, or `/kit-help`) recommends a route and drafts one prompt without starting work.

    claude plugin install kit-router@agent-kit

## Parts

| Part | File | When it runs |
|---|---|---|
| Skill | `skills/kit-router/SKILL.md` | Slash-only (`/kit-router <task>`): maps an unstructured prompt to ≤2 installed skills, prints `Kit route: ...`, pauses before repo-scaffolding or multi-agent harness skills, and executes |
| Skill | `skills/kit-help/SKILL.md` | Model-invocable (or `/kit-help <question>`): strictly read-only advisor recommending ≤2 installed skills, close-call notes, and one ready-to-send prompt |

Adds zero always-on rule words and zero hooks. Reads only already-loaded `rule:` lines and the session skill catalog, so partial installs never get routed to uninstalled skills.

Back to the [plugin list](../../README.md#plugin-docs).
