# FACTS

Owner: main session

## F: Facts (observed)

| ID | Claim | Evidence |
|---|---|---|
| F1 | The project pins Python 3.11 | .python-version |
| F2 | The wheel is 4.2 MB | `ls -l dist/`, 2026-11-25 |

## D: Derivations

| ID | Conclusion | Rests on | Rule |
|---|---|---|---|

## H: Hypotheses (open)

| ID | What might be true | What would settle it |
|---|---|---|
| H1 | Most of the wheel is the bundled fonts | list the wheel's contents |

## T: Tests

| ID | Variable changed | If true | If false |
|---|---|---|---|
