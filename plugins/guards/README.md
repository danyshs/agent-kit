# guards

Hooks that set a floor on sub-agent briefs and fan-outs, refuse launches over the budget you typed or above a model price ceiling, and stop a turn past a token cap.

    claude plugin install guards@agent-kit

Needs python3. Without it the hooks can't check anything, so a sub-agent launch is refused and other tool calls go through with a warning.

## Parts

| Part | File | When it runs |
|---|---|---|
| Rule | `rules/guards.1.json` ([plain copy](../../rules/guards.md)) | In context from the start of every session: budget protocol, caps, what to do on refusal, when to read the orchestration skill |
| Skill | `skills/orchestration/SKILL.md` | Before a fan-out or loop: whether to fan out at all, how to decompose, how to bound context. The hooks enforce the limits; the skill covers the judgment calls |
| Claude Code hook | `scripts/guard.py agent` | Before every sub-agent launch: brief minimum, model ceiling, launch cap, then the budget |
| Claude Code hook | `scripts/guard.py turn` | Before every tool call: the turn's token cap |
| Data | `scripts/prices.json` | Per-token API prices and the ceiling |
| Tests | `tests/test_guard.py` | `python3 -I plugins/guards/tests/test_guard.py`; add `--mutants` to check the tests catch planted bugs |

Spend is read from the session's own logs: each sub-agent's usage, priced from `prices.json`. A byte-offset cache (`guard-spend-cache.json`) remembers what has been counted, so an unchanged log costs nothing on the next launch. A launch is refused when what's spent, plus the floors still held by earlier launches, plus a floor for the new launch is over the budget. Launches sent in one message all read the spend from before any of them ran, so each allowed launch holds its floor until its sub-agent's first reply lands, or 10 minutes pass.

## Settings

| What | How | Default |
|---|---|---|
| Sub-agent budget | Type `budget $5` or `budget off` as the first line of a message. Claude may also propose one, ending its reply with `proposed budget $N`; a plain "yes" approves it, up to $20 a session. A typed budget line wins over approved proposals, and the guard says so when it ignores them. | No budget line: launches stop at $10 a session |
| Turn cap | Type `turn cap 30m` or `turn cap off`. | 10 million tokens per turn |
| Turn cap default | The `GUARD_TURN_CAP` environment variable, set in settings; `20m` replaces the default, `off` lifts it everywhere. A typed line wins over it, and a bad value falls back to 10M. | 10M: the variable only changes the default when set |
| Launch cap | Type `launch cap 6` or `launch cap off`. Counts launches whose sub-agents haven't replied; a reply frees its slot. Blocked at the cap with nothing else to try, the escalation names this line. | At most 4 launches waiting at once |
| Model ceiling | The `ceiling` entry in `scripts/prices.json`. | Opus 5.5: anything priced above it is refused |
| Flat-rate pause | A launcher that runs on a flat subscription (its own model side, kept in bypass mode) sets the `GUARD_FLAT_RATE_MARK` environment variable on the session to any value other than `0`. While both the marker and bypass mode hold, the budget and turn cap pause and every sub-agent launch prints `guard: flat-rate pause active (ceiling still enforced)`, so the pause is visible in the session log. Switching the session to a metered model flips the mode and the caps return; the model ceiling always applies either way. Transcript text can never set the marker (only the environment can), and `0` or empty never counts. | Off: the marker must be set by a launcher and the session must be in bypass mode |

## The brief check

Every sub-agent launch needs a brief that states an objective (40 characters or more) and an explicit output bound: a format, a scope, or a round/word/line limit. `GUARD_BYPASS_BRIEF=1` in the prompt overrides one launch; a read-only explore agent with no other launch outstanding skips the check. A third consecutive refusal names the override directly.

**When a guard stops Claude**, Claude stops calling tools, quotes the refusal line and waits. The third consecutive refusal of one check says so and names the bypass; any pass of that check resets the count:

- Turn cap: any reply starts a new turn, and the count starts again from zero. For a long task, put `turn cap 30m` on the first line of a message; it holds for the rest of the session, up to `100m`. `turn cap off` lifts the cap for that one turn only.
- Budget: reply `yes` to a message whose last line is `proposed budget $N`, or put `budget $N` on the first line of a message to set the figure yourself. A typed budget wins over approved proposals.

## Files it writes

In the session's log folder, next to its `subagents/` folder:

- `guard-launches.jsonl` — one line per allowed launch whose sub-agent hasn't replied yet, with the time and the floor it holds. Rewritten under a lock; lines older than 10 minutes drop.
- `guard-spend-cache.json` — counted usage per sub-agent and the byte offset it was counted to, so unchanged logs are never re-parsed. Corrupt or stale entries are discarded, never trusted.
- `guard-denials.json` — how many refusals in a row per check, for the third-refusal messages.

With `budget off` only the denials file is written. Everything else it reads comes from the session logs Claude Code already writes.

Back to the [plugin list](../../README.md#plugin-docs).
