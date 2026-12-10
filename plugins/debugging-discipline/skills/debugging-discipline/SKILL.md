---
name: debugging-discipline
description: The nineteen debugging rules in full, each with the incident behind it. Read when debugging, fixing a type error or linter warning, or writing a check, gate or stop condition.
---

# Debugging and type-fixing discipline, in full

Rules 1-7 cover small, clear fixes. Rules 8-19 are for the bugs that survive first attempts: a defect that only shows inside a big system, a check that passed while the thing was broken, a targeted claim nobody tested. Each is here with what to do and the incident it came from.

## 1. Read the dependency's own types before searching the web

When typing code against a library, or working out how to call it, the library's own type definitions come first: ahead of docs, web search and issue trackers. It has usually solved its own version of your problem already.

- Before a web search, grep the dependency for its annotations on the symbol: `@class`, `@type`, `@overload` in Lua, `.d.ts` files in TypeScript, type stubs in Python.
- Incident: a long detour through a type checker's issue tracker for a UI library's constructor type. The answer ("the class, or its constructor function") was in the library's own source the whole time.

## 2. A partial win does not reset "two tries, then change tracks"

If an approach fails twice, change tracks. A partial success (the error count dropped a bit) tempts you to keep tuning the same idea.

- After two changes that haven't fully fixed the error class, write one sentence before a third: "what would I do if this approach were off the table?"
- A metric moving partway is not evidence the approach is right. It can be the wrong seam giving a partial result. Incident: a shared base class cut type warnings from 301 to 256, and that partial win kept it alive for hours; the real fix was each module's export type.

## 3. State the code fact that makes a diagnostic true before fixing it

A linter or compiler points at a symptom, not the cause.

- For each warning, write one line of what is actually true in the code there (what this function takes, what this module exports, what the real call passes) before touching it.
- Check the mundane before the exotic: preferences, toggles, caches and rate limits get read before races, corruption or exotic timing are hypothesized.
- The same law covers claims about your own tooling: what a harness copies, when it starts, what it catches is stated only after reading the code that implements it, naming the file and line. Incident: an agent told the user its copies were safe during a mutation pass, from belief; the copies had pulled the live tree.
- Incident: an "extra argument" warning was "fixed" by annotating the function it pointed at, when a different call was the one passing the extra argument. A false preference setting was reported as a dead input for half a day.

## 4. Make the check a gate, not a side quest

A quality metric checked only by hand regresses.

- Commit a check script that runs the real check, prints results by category, and exits non-zero when the count passes a recorded baseline. Compare by message, not line number, so a moved line can't hide a new problem.
- A gate's default for an input path must resolve in every checkout of the repo. One that resolves only in one checkout's layout is a bug, not a caller chore to set with an environment variable.
- A baseline is for inherited debt and only goes down. New code starts at zero (rule 6).
- Run it in the one done-gate, with formatting and tests.
- Incident: a run script's default path only resolved in one layout; in a worktree its case-format step silently failed.

## 5. Exit code 0 is not proof: assert on the output

Many tools print a fatal error and still exit 0: headless editors, interpreters in script mode, `set +e` shells, `cmd | tee`, `cmd; echo done`.

- When a gate's pass condition is "no errors", capture stdout and stderr and assert they're empty, or that they match the expected success line.
- State the pass condition in words ("startup prints nothing"), then check exactly that. "Tests pass" means the pass line is present and the fail count is 0.
- Incident: an editor config crashed on every launch, but its headless startup check still exited 0. The gate stayed green and the broken config shipped. The error was on stderr the whole time.

## 6. Warnings are defects, and static types are mandatory

- Keep warnings at zero. Once "a few known ones" are tolerated, a real new one hides in the pile.
- Don't silence a warning unless you can say in one line why the tool is wrong here. Scope the suppression to that one spot and write the reason beside it.
- Annotate types at every boundary (function parameters and returns, module exports, anything crossing a file) in any typed and linted language.
- Read the warning's reasoning before dismissing it. Most "false positives" are the tool being right about something you hadn't noticed.

## 7. A stop or budget guard must be seen to trip, and must fail closed

- Before relying on a stop condition (a cost cap, a loop bound, a kill switch), run it once on an input that should trip it, and watch it trip.
- If the check itself errors, stop. In a shell `if`, an erroring check reads as false and the loop runs on.
- For unattended paid loops, read the output on every pass, not once at the end.
- Incident: a "stop over 7 credits" check compared numbers with a tool that can't compare. It errored on every pass, read as false, and nothing stopped.
- A gate says what it measured and fails when that shrinks. A glob matching no files, or a disabled rule, makes a check pass by seeing nothing. Point the gate at an empty scope once and watch it fail, and have it print its file or rule count on every run.
- Controls assert their own it-ran marker and print their count; an asserted count of zero fails the run before any result is quotable.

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

## 10. A live proof is bound to the code state it proved

A live end-to-end proof (a real run, a real device) certifies exactly the code that was running when it passed. It does not certify the plan, the seam, or the next edit.

- Any edit after the proof, not just at the probed seam but anywhere in the changed path, voids it. The done gate re-runs the proof against the final code.
- Never change production code to serve test convenience (an injection seam, a mock hook) without re-proving the production path. Tests that always inject never cover the unwired caller.
- Incident: a live pairing proof passed, then the process-spawn seam was refactored for the tests. Every test injected the seam and stayed green while production crashed on every launch of one platform.

## 11. Platform and off-by-default claims are guards, tested where they claim off

"Mac-only", "Windows untouched", "off by default": any per-platform or per-conditional claim in prose (a spec, a pull request, a commit message) is a guard, and rule 7 applies to it.

- A test must assert the behavior stays off where the claim says it is off, and fail if the gate is removed. A validation on the other platform that never executes the changed path proves nothing about it.
- Incident: a retry logic added for an error that is rare on one platform triggered on the others, where that error is ordinary. The other platform's validation was green precisely because the changed path never ran. The gate existed in the design doc, never in code.

## 12. The done gate includes a run of the real entrypoint with no hooks

For any CLI, daemon or long-lived tool: the done gate runs the real entrypoint of the final code at least once with no test hooks, a real binary with real dependencies and nothing injected.

- Assert the answer that matters (a discovery returns, a command completes), and for a CLI, that the process ends when its work ends. Exit code alone proves nothing (rule 5).
- Incident: two shipped defects found in review on the same day: a production-path crash every injected test missed (rule 10), and background lookups that kept a CLI alive up to five seconds after its search ended. The same class of hang had cost an 89-second test freeze earlier in the same session, and the lesson had been fixed locally but never generalized.

## 13. Provenance first on shipped components

A symptom in a system that assembles its own runtime from parts it unpacks or copies at build or first-boot: the first forensic act is an inventory of those components, before system-level theories (display server, loader, kernel, vendor drivers).

- Check for reference-free self-signatures: a payload with no version resource sitting where versioned builds carry one, a byte size wildly off the component's real build. Each is a flag to investigate, never a proof.
- Then run a hash census against a reference independent of the shipping pipeline, ideally the component's own build from source. Never another shipped copy: every pipeline, upstream included, can carry the same defect.
- Incident: a poisoned system component matched all four application trees byte-identically, a pristine upstream clone included, matched no local build, and still cost days of display-server and compatibility-layer theories.

## 14. Count the log signature before theorizing

In that same first forensic window, read the log as data.

- Take unclipped counts of repeated literal lines, per run, each mapped to what in the stack emits it. A flood of identical lines is a signature.
- A truncated grep sweep is a broken probe (rule 9).
- Incident: one storming leg of a session carried 7,407 nil whole-window redraws and 661 cross-process erase drops, while the clean leg an hour earlier carried near zero of both. The theory queue ran elsewhere first.

## 15. Pin the observable first

Diagnosis begins with one written sentence: which surface, which values, what rhythm, and what is not involved.

- "Is the symptom present?" is answered only in the observable's own evidence class, never by debug-channel quietness: a "quiet boot" claim that verified channel silence, not pixels.
- The user's unprompted live report is ground truth, unconditionally. It is never re-verified by instrument.
- Answers to the session's own questions are only as good as the question: pin the observable, then write the question so a wrong state answers "no". A "yes" to an unpinned question once recorded the wrong color for a grey box.

## 16. Your own perception is a probe

A capture (a screenshot, a frame, a trace) is judged by a numeric scan, never by eye.

- A description of an image is instrument output, subject to rule 9's first-suspect law like any hand-rolled probe. If you cannot scan it, say so.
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
- Writers of the calling code read the rows, never the source headers. The distill-then-build-blind rule in the single-evidence-ledger skill, if you use that plugin, is this rule for any source you cannot simply copy: constants cross as recorded rows, never as a header the writer read.
- Incident: three hand-counted vtable lookup tables "ran" for two days while calling the wrong functions.
