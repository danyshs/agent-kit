# Deep reproduction: rules 8, 9 and 14-19

Load when a bug has survived two or more fixes or three rebuilds, when a hand-rolled probe exists, when judging a visual capture, or when a binary interface is involved.

## 8. A standalone replayer after three app-level attempts

When a bug only appears inside a big app, the app is a delivery vehicle for one request to a lower layer (a driver call, a syscall, a server request). Move down to that boundary, don't keep rebuilding the app.

- Dump the exact request, input bytes plus full state, at the app-to-system boundary, and build a standalone replayer against the same backend. The loop becomes "edit one flag, rerun, seconds" instead of "rebuild, reinstall, reproduce by hand".
- Don't wait for frustration: at about three app-level iterations, a replayer is a few hours and pays for itself on the first run.
- Bank the bytes the moment the failure appears. In a library you own, log the full request state on failure, a digest on error: that log is the replayer's input, and the bug report's repro.
- When the replayer does not reproduce, that's a finding too, not a failure: the bug lives in the delta between the captured request and the replayer's. Enumerate that space (state fields, environment, timing, context) and test cheapest first, one variable per run.
- Streams that rotate are armed before the run: filtered, written to file. Saving bytes when the failure appears may be too late, the buffer may already have rotated clean.
- The harness must match the defect's environment, not your convenience. A defect in native dispatch semantics may not reproduce under CPU emulation, and a harness that fails where the target never fails is a false positive: validate the harness against one known-good native run. If the defect is an emulation artifact of the target itself, the harness reproduces under emulation.
- Incident: more than twenty application builds over two weeks never isolated a stage of a graphics-pipeline failure. After capturing the failing batch's modules and state and building a replay tool, about forty answer-runs in one afternoon named a complete reversible triplet: shader module, blend factor, attachment format.

## 9. The probe itself is suspect number one

A hand-rolled anything (a parser, a harness, a generator) that produces a surprising result is indicted before the target is.

- Validate it against reference tooling on the same input before trusting what it reports: diff against a reference disassembler or decoder, or round-trip. Incident: a replay tool's layout parser read an operand from the wrong word for its entire first series; a one-line census against a reference disassembler found it.
- Re-run the known-good baseline after every probe change. A baseline that silently changed means the probe changed, not the world. Guard the probe's infrastructure states too: a path that crashes the backend made synthetic tests report a process abort instead of the answer.
- A surprising standalone result plus a passing baseline says "delta", not "done": enumerate the difference space.
- A run that leaves zero facts makes the probe itself the first suspect, not the stack. Before theorizing a fault, decode its small values against the probe's own argument constants: one "pointer 0x40" was the probe's own Width, another value was its own format code.
- Test assertions are pinned the same way: an expected string matched against a recorded artifact is pasted from the artifact's printed output before the assertion is written, never recalled from memory. An assertion written before the artifact is opened is the smell.
- Incident: two memory-written test checks in one evening, one aimed at the wrong fixture and one dropping two fields of the expected string, each caught only when it failed a run.

## 14. Count the log signature before theorizing

In the first forensic window, read the log as data.

- Take unclipped counts of repeated literal lines, per run, each mapped to what in the stack emits it. A flood of identical lines is a signature.
- A truncated grep sweep is a broken probe (rule 9).
- When inspecting a large captured profile, trace, or heap snapshot during deep repro, transform the raw artifact into a queryable table (e.g. SQLite, one row per sample/frame/node) before reading. An unsymbolicated frame is not yet a diagnosis; without a paired before/after capture, mark the finding as the strongest hypothesis the artifact supports, not a confirmed cause.
- Incident: one storming leg of a session carried 7,407 nil whole-window redraws and 661 cross-process erase drops, while the clean leg an hour earlier carried near zero of both. The theory queue ran elsewhere first.

## 15. Pin the observable first

Diagnosis begins with one written sentence: which surface, which values, what rhythm, and what is not involved.

- "Is the symptom present?" is answered only in the observable's own evidence class, never by debug-channel quietness: a "quiet boot" claim that verified channel silence, not pixels.
- The user's unprompted live report is ground truth, unconditionally. It is never re-verified by instrument.
- Answers to the session's own questions are only as good as the question: pin the observable, then write the question so a wrong state answers "no". A "yes" to an unpinned question once recorded the wrong color for a grey box.

## 16. Your own perception is a probe

A capture (a screenshot, a frame, a trace) is judged by a numeric scan, never by eye.

- A description of an image is instrument output, subject to rule 9's first-suspect law like any hand-rolled probe. If you cannot scan it, say so.
- For visual parity checks, the baseline is the spec: no harness edits, no baseline tampering, and no component restructuring just to make a pixel diff pass. If the baseline looks wrong, stop and ask instead of editing it.
- Incident: a session reported a "rendered menu" from a capture that was 99% black.

## 17. No unforced changes to the cause count

Neither multiply nor collapse causes without evidence.

- A second cause may be hypothesized only when an observation separates it, and a split or a merge names that separating observation. Without one, it is a re-description, not a model.
- The test runs both directions: one observation showing both sides' markers present together refutes the split (or the merge).
- Incident: a "two decoupled defects" model died the moment both suspects' markers coexisted in one boot log.

## 18. Instrumentation writes verdicts, not asserts

- Anything that can die writes its reason unbuffered: flushed stderr or its own file, never a console that flashes and closes. The runner captures stdout and stderr beside the facts.
- Instrumentation asserts nothing on values the tested thing produced. A refused call, a returned size, an unexpected value becomes a `FAIL` or `NOT-AVAILABLE` verdict with the actual value in the reason string. Asserts are for conditions the harness itself guarantees.
- Incident: an assert on a device-returned value destroyed a real answer by crashing the probe, and an error message lost to a 0.2-second console flash cost a day.

## 19. Binary-interface constants come from a recorded read pass, never memory

Slot ordinals, struct offsets, vtable indices and enum values crossing a binary interface are recorded in a read-and-record pass: a facts file or ledger rows.

- A committed gate re-derives every constant against that record before new constants ship.
- Writers of the calling code read the rows, never the source headers. The distill-then-build-blind rule in the single-evidence-ledger and rhino-owl skills is this rule for any source you cannot simply copy: constants cross as recorded rows, never as a header the writer read.
- Incident: three hand-counted vtable lookup tables "ran" for two days while calling the wrong functions.
