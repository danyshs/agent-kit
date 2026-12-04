# FACTS

Owner: main session

## F: Facts (observed)

| ID | Claim | Evidence |
|---|---|---|
| F1 | The API listens on port 8080 | `lsof -i :8080` output, 2026-11-20 |
| F2 | Tokens expire after 15 minutes | src/auth.py:12 |

## D: Derivations

| ID | Conclusion | Rests on | Rule |
|---|---|---|---|

## H: Hypotheses (open)

| ID | What might be true | What would settle it |
|---|---|---|
| H1 | The cache is the slow path | time a request with the cache off |

## T: Tests

| ID | Variable changed | If true | If false |
|---|---|---|---|
