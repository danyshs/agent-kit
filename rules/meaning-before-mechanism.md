rule: meaning-before-mechanism

# Patches in code you don't own

Before proposing a fix to a codebase with maintainers whose first review matters, read the `meaning-before-mechanism` skill. Its six rules: the invariant from source, before changing how a structure is handled; a command site may shape its values, a record may not; an assert is the owner's stated belief; the maintainer's first objection, in their own vocabulary; green tests prove it runs, not that it belongs; the one question that would kill the patch, answered from source.

Hooks, config and style rules that are yours alone never ship in a foreign repo, its patch, or its message.
