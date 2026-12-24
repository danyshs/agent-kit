# rhino-owl

Throwaway prototype runs for questions only running things can answer. Keeps the findings, throws the code away.

    claude plugin install rhino-owl@agent-kit

Needs [`guards`](../guards/README.md), which counts each run's spend like any sub-agent's.

## Parts

| Part | File | When it runs |
|---|---|---|
| Rule | `rules/rhino-owl.1.json` ([plain copy](../../rules/rhino-owl.md)) | In context from the start of every session: when a question calls for it |
| Skill | `skills/rhino-owl/SKILL.md` | Claude reads it before proposing a run: roles, hard lines, how to write and run a launch sheet, and the clean-room rules (distill to fact rows, then build blind) |
| Helper script | `scripts/rhino.py` | Only when running an exploration (Claude Code or Antigravity, auto-detected from `--session`): starts the rhinos and then the Owl, whose brief is `brief/owl-brief.md`. Ships synced copies of `guard.py`, `agy_guard.py`, and `prices.json` |
| Tests | `tests/test_rhino.py` | `python3 -I plugins/rhino-owl/tests/test_rhino.py` |

## Finding out by running things

Some questions can't be answered by reading: the docs are thin, the forums disagree, or the answer is in code you can't see. The Rhino-Owl model is prototype-driven: build quick prototypes to learn what's true, then throw them away. EGM decides *how to build* something; this finds out *what's true*. Its rows can feed a design doc as evidence, and either works without the other.

```mermaid
flowchart LR
    A["Claude names what it read<br/>and why that didn't settle it"] --> B["Launch sheet: up to 4 routes,<br/>each with a model and a dollar cap"]
    B --> C{"You approve<br/>the budget"}
    C --> R1["Rhino 1"] & R2["Rhino 2"] & R3["Control rhino:<br/>a route expected to be weaker"]
    R1 & R2 & R3 --> O["Owl: a fresh run reads what they<br/>built and how they failed"]
    O --> L["Rows for FACTS.md"]
    R1 & R2 & R3 -.-> X["Rhino code thrown away"]
```

- **Rhinos** each charge down one route with almost no planning. Each runs headless (`claude -p` on Claude Code, `agy -p` on Antigravity; `opus <-> neon`, `sonnet <-> helium`, `haiku <-> hydrogen`) in its own git worktree, with the OS sandbox, a deny list and a git push fence. A rhino can't push: the launch sets git's push URL to a dead one, and refuses a remote that sets its own. A failed rhino is a finding, not a waste.
- **Controls** make comparisons rest on results, not opinion.
- **The Owl** never picks a winner; that's your call. Building the real thing afterwards is a normal task, with the Owl's rows as evidence.
- **Rhinos start bare on purpose:** none of your rules, CLAUDE.md, settings, hooks, plugins or MCP servers. That keeps them cheap. To load your rules anyway, ask Claude to add `scaffolding` to the launch sheet (the skill shows how). It can load your user or project settings, or only the rule files you name. A heavier start comes out of each rhino's cap, so raise the caps to match.

## Files it writes

Worktrees under `.claude/worktrees/`, removed once you accept the Owl's rows; and next to the launch sheet, a results file, `proposed-ledger.md` and `rom-evidence/`.

Back to the [plugin list](../../README.md#plugin-docs).
