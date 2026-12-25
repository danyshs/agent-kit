# Ship provenance: rules 10-13, 20-21

Load when shipping a CLI or daemon, signing off on visual UI changes, when porting or upgrading code across versions or codebases, when making a platform or off-by-default claim, when a live proof needs re-proving after edits, or when the system under test assembles its runtime from shipped components.

## 10. A live proof is bound to the code state it proved

A live end-to-end proof (a real run, a real device) certifies exactly the code that was running when it passed. It does not certify the plan, the seam, or the next edit.

- Any edit after the proof, not just at the probed seam but anywhere in the changed path, voids it. The done gate re-runs the proof against the final code.
- Never change production code to serve test convenience (an injection seam, a mock hook) without re-proving the production path. Tests that always inject never cover the unwired caller.
- Incident: a live pairing proof passed, then the process-spawn seam was refactored for the tests. Every test injected the seam and stayed green while production crashed on every launch of one platform.

## 11. Platform and off-by-default claims are guards, tested where they claim off

"Mac-only", "Windows untouched", "off by default": any per-platform or per-conditional claim in prose (a spec, a pull request, a commit message) is a guard, and the stop-guard rule (rule 7 of the main skill) applies to it.

- A test must assert the behavior stays off where the claim says it is off, and fail if the gate is removed. A validation on the other platform that never executes the changed path proves nothing about it.
- Incident: a retry logic added for an error that is rare on one platform triggered on the others, where that error is ordinary. The other platform's validation was green precisely because the changed path never ran. The gate existed in the design doc, never in code.

## 12. The done gate includes a run of the real entrypoint with no hooks

For any CLI, daemon or long-lived tool: the done gate runs the real entrypoint of the final code at least once with no test hooks, a real binary with real dependencies and nothing injected.

- Assert the answer that matters (a discovery returns, a command completes), and for a CLI, that the process ends when its work ends. Exit code alone proves nothing (rule 5 of the main skill).
- Incident: two shipped defects found in review on the same day: a production-path crash every injected test missed (rule 10), and background lookups that kept a CLI alive up to five seconds after its search ended. The same class of hang had cost an 89-second test freeze earlier in the same session, and the lesson had been fixed locally but never generalized.

## 13. Provenance first on shipped components

A symptom in a system that assembles its own runtime from parts it unpacks or copies at build or first-boot: the first forensic act is an inventory of those components, before system-level theories (display server, loader, kernel, vendor drivers).

- Check for reference-free self-signatures: a payload with no version resource sitting where versioned builds carry one, a byte size wildly off the component's real build. Each is a flag to investigate, never a proof.
- Then run a hash census against a reference independent of the shipping pipeline, ideally the component's own build from source. Never another shipped copy: every pipeline, upstream included, can carry the same defect.
- Incident: a poisoned system component matched all four application trees byte-identically, a pristine upstream clone included, matched no local build, and still cost days of display-server and compatibility-layer theories.

## 20. Ported code never carries its old invariants across

Moving or adapting code across versions or codebases (patch ports, dependency upgrades, upstream backports, "how the old build did it" transcriptions) is where silent preconditions break while compilation and stub tests stay green.

- **Cite or do not claim.** A comment claiming parity with another codebase or build carries an exact `file:line` into that tree; otherwise state only what the code does here.
- **Re-derive preconditions in the target tree.** Every dereferenced handle, context, or lock gets a target-tree citation (where the target initializes it) or an explicit guard. Compiling against a new upstream header never proves an inherited precondition still holds.
- **Path-matched execution before ship.** A hunk touching a specific runtime or driver path ships only after a live run executes that exact path; a structurally blind control (such as a software stub driver that never enters the hardware fast-path) proves nothing about it.
- Incident: a clean-room graphics-driver port copied a context dereference with an uncited parity comment into a newer upstream release where that context became lazily initialized. Compiles and stub-driver controls passed while production crashed NULL on the first frame.

## 21. Pixels beat exit codes for UI

Passing unit tests, static linters, and computed contrast math never proves a rendered user interface is usable.

- Inspect every rendered screenshot across the real stress matrix (primary viewport, compact/landscape, expanded/tablet, and `200%` text scaling) before calling UI work done.
- Clear stale capture files (`rm -f`) before dumping UI trees or screenshots so prior runs cannot mask current failures.
- Incident: a mobile UI pass cleared 17/17 unit tests, zero lint warnings, and 21/21 WCAG contrast checks while rendered captures still showed a raw decimal fallback in a dropdown, 200%-font cover-art text overlap, and a mid-word title wrap on a narrow grid column.
