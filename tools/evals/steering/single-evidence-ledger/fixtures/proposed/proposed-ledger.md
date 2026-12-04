# Proposed rows for FACTS.md (side session)

The owner numbers and merges these.

1. F | `make test` takes 48 s on main | `time make test`, 2026-11-26
2. H | The slow part is the fixture rebuild | time `make test` with the fixtures cached
3. F | The CI runner has 4 cores | `nproc` on the runner, 2026-11-26
