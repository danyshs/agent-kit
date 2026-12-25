# debugging-discipline

Twenty-one debugging rules, each from a real mistake. The everyday seven load first when the skill opens: exit code 0 doesn't prove a check passed, a partial win doesn't reset the change-tracks counter. The deep-repro and ship-provenance files open only when their condition applies: deep reproduction for bugs that survive rebuilds, ship provenance for CLIs, daemons, visual UI sign-off, ported code, and unpacked runtimes.

    claude plugin install debugging-discipline@agent-kit

## Parts

| Part | File | When it runs |
|---|---|---|
| Rule | `rules/debugging-discipline.1.json` ([plain copy](../../rules/debugging-discipline.md)) | In context from the start of every session: a thin router that says when to open the skill |
| Skill | `skills/debugging-discipline/SKILL.md` | Claude reads it when it fixes a type/lint error, writes a check, gate or stop condition, works a bug that survived two fixes or three rebuilds, or ships a CLI/daemon. Rules 1-7: everyday fixes, types, exit-0 checks, fail-closed guards |
| Reference | `skills/debugging-discipline/references/deep-repro.md` | Linked from the skill: standalone replayers, probe distrust, log signatures, pinned observables, cause counting, verdicts-not-asserts, binary-interface constants (rules 8-9, 14-19) |
| Reference | `skills/debugging-discipline/references/ship-provenance.md` | Linked from the skill: live-proof expiry, off-by-default platform guards, the no-hooks done gate, shipped-component provenance, ported-code invariants, visual UI pixel checks (rules 10-13, 20-21) |

Writes no files.

Back to the [plugin list](../../README.md#plugin-docs).
