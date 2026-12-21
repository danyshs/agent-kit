---
version: "1.2.0"
name: meaning-before-mechanism
description: The six rules for proposing a fix to a codebase you don't own: the invariant from source, command or record, an assert is intent, the maintainer's first objection, green is not right, and the killer question. Read before writing or sending any patch to a project with its own maintainers.
---

# Meaning before mechanism, in full

The meaning-before-mechanism rule says when to read this. It was written after a patch that worked and was still wrong: a fix to make a large application run under a compatibility layer, where every arithmetic check and a virtual-machine A/B test passed, and the maintainer's review still rejected it. The patch made a ledger lie: it rounded entries describing mappings that already existed, instead of shaping them at allocation, where rounding is legal.

Read these rules before writing the patch, and again before sending it.

## 1. The invariant, in one sentence, from source

"What does `<struct>` MEAN: what does its producer promise its consumers?" If you can't write "`<struct>` MEANS X", naming the file and line, before changing how it is handled, the patch is premature.

- When there is no spec, the previous implementation IS the spec. It is sitting unread in the same repository.
- Answer "why is it shaped this way?" from the record, not by guessing from current code: read the commits and PR discussions that introduced the target and each later change. Cite what the authors wrote verbatim, label your own inferences explicitly, and state what the record does not answer.
- When a shipped component is the suspect, it is never edited: inventory it, compare it, fix the runtime or platform layer that ships it.
- The rejected patch above is the incident: the older version of the same function only checked alignment, and that looseness was the contract.

## 2. Command or record?

Is the value an instruction to do something, or a report of something already done?

- A command site may shape its values (rounding at allocation is legal).
- A record site may not (rounding a mapping that exists makes the ledger lie).
- Same macros, opposite legality. "It matched its neighbours" pattern-matches the tokens, not the operation.

## 3. An assert is intent, not an obstacle

A guard in a decades-old codebase is the owner's stated belief. Absorbing it needs evidence the owner agrees the belief is wrong: their docs, their commits, their own fix to the same problem.

- Fellow consumers fixing the problem on their own side is evidence the owner expects producer-side fixes, not consumer-side rounding.

## 4. The maintainer walk

Simulate the owner cold-reading the patch; write their first objection in their vocabulary before sending anything.

- If you can't write it, you don't know the design yet; find what's missing before the patch ships.
- Patch shape is review surface: one concern per patch, ~100-300 lines unless mechanical or generated. A drive-by refactor bundled into a behavior fix makes the maintainer approve two changes to get one; split it out.
- The actual first reply to the incident above carried a second kill nobody had simulated: the test setup paired two versions of the runtime that never shipped together. Unexamined setup is part of the patch.

## 5. Green is not right

Tests, number scripts and virtual-machine A/B tests validate consequences, never legitimacy.

- Label each green check with the one line it does not prove: "it runs" says nothing about whether the ledger should lie.
- Stacked green checks feel like certainty and prove nothing about the question that matters.

## 6. The killer question, written before shipping

Name the one question whose answer kills the patch, answer it from source before it leaves your machine, and write it next to the patch.

- The incident's killer question: is this ledger a mirror of reality, or a request? Answerable from source in minutes, at any time before the patch was written.
- Look where grep stops before shipping: check pinned dependency source and local patches, teardown/async timing, wire or ABI formats, and downstream consumers three hops out. Where cheap, prove the load-bearing safety fact by running real code instead of writing it up.
- If no killer question can be named, that gap is wearing a disguise.

## Where these plug in

- A design doc for a foreign-code fix lists the invariant sentence and the maintainer-walk objection as premises.
- An adversarial review of such a doc attacks the answers to rules 1-4, not just the plan.
- House rules never masquerade as upstream convention. Before touching a foreign repo, list which of your local hooks, config and style rules are yours alone: commit-message habits, signing settings, linter add-ons. They stay out of the repo, the patch, and its message.
