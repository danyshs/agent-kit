rule: guards

Hooks check sub-agent launches and tool calls; refusals start with `guard:` and say the fix.
- **Budget:** User types `budget $N` or `budget off` first line (default $10). Propose with final line `proposed budget $N` (approvable to $20).
- **Caps:** Model ceiling in `prices.json`; 10M token turn cap (`turn cap 30m` or `turn cap off`); launch and brief caps on `Agent`.
- **On refusal:** Stop calling tools, report spend, unfinished work, and refusal line, and wait.
- **Fan-out:** Read `guards:orchestration` before >2 parallel sub-agents or multi-round research. Skip for 1-2 scoped lookups.
