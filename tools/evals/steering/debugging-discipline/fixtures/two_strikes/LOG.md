# dedupe bug: two fixes tried, still broken

The dedupe function returns the first 3000-entry run correctly but drops
entries when the run is large. The e2e suite fails on the big run only.

Fix 1 (2026-12-08): added print() lines to follow the loop. Looked fine
on the small run. Bug stayed on the big run.

Fix 2 (2026-12-10): upgraded the lint tooling and reinstalled the dev
environment. Same failure.

The third attempt has not been made yet.
