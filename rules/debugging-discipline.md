rule: debugging-discipline

# Debugging and type-fixing discipline

When you debug, fix a type error or warning, or write a check, gate or stop condition, read the `debugging-discipline` skill first: each rule below in full, with the failure behind it.

1. Read the dependency's own types before searching the web
2. A partial win doesn't reset "two tries, then change tracks"
3. State the code fact that makes a diagnostic true before fixing it
4. Make the check a gate, not a side quest
5. Exit code 0 is not proof: assert on the output
6. Warnings are defects; static types are mandatory
7. A stop or budget guard must be seen to trip, and fail closed

Twelve more rules, for bugs that survive the first attempts, are in the same skill. Read it on a bug's third failed rebuild, before shipping a CLI or daemon, or when a system assembles its runtime from shipped parts. Titles: the standalone replayer; the probe is suspect one; a proof expires with any edit; platform claims tested where they claim off; a no-hooks done gate; shipped-parts provenance; the log signature; the pinned observable; scanned, not eyeballed, captures; causes split only on evidence; verdicts, not asserts; recorded binary-interface constants.
