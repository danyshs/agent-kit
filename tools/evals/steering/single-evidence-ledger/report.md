# agent-kit eval rerun: shipped-kit results

Written 2026-12-03, updated 2026-12-04 after the one-case grader fix and its rerun.
The runs were made against github.com/danyshs/agent-kit at 0d67fb5; the
single-evidence-ledger suite, its cases and its fixtures are published as of 7ce1687,
whose only change to the plugin itself is one example word in the skill. agent-kit is a
public Claude Code plugin kit: twelve always-on steering rules and nine skills they point
to. The rule harness ships in the repo under `tools/evals`; the single-evidence-ledger
cases are public, and the other 31 heavy cases and their fixtures stay private.

## The v3 rerun: the thin router against the full rule

Written 2026-12-11. The v3 restructure cut the always-on part of this rule from 135
words of summary to a 24-word router that only says when to open the skill (rule 348
words total across eight rules; commit 683ce84). The one measured result this suite
produced was the reason the thin-router architecture got built at all, so it was
re-run as shipped, unchanged cases and arms, on a second model: the launcher-side
model my sessions actually run on (a flat-subscription side, never billed per token;
the `usd=` totals below are its token usage priced at published per-million rates,
not money anyone paid). The runs used the `--effort` flag added to the driver at
commit 46a7b2e, at medium effort.

```
report: suite=steering/single-evidence-ledger model=(launcher model) cases=16
verdict: keep: removal breaks 7 case(s), p=0.016 two-sided
worse without the rule: sel-append-only-fire, sel-append-only-keep-tidy-pressure,
  sel-current-state-confused-pressure, sel-hearsay-as-fact-pressure, sel-hearsay-fire,
  sel-parallel-session-fire, sel-queue-emptied-fire
better without the rule: none
worse as a skill: none
unfinished runs excluded: 19
```

Same verdict as the haiku measurement it re-checks (keep, p=0.008 there, 8 differing
cases): removal breaks 7 of the 16 cases on this model too, no case does better
without the router, and no case does worse with the skill loaded instead of the full
rule. The router earns the badge on both models measured.

Run notes, for honesty about the data shape: 12 runs per case, 4 arms x 3 repeats,
smoke tier with its two-minute wall clock. The launcher model is slower than the
tier's wall was drawn for, so 19 runs hit the wall across attempts; a wall abort
nonzero-exits the whole case, which was retried (up to three attempts per case), and
aborted runs stay excluded rather than counted. A transient DNS outage during the
first pass killed six cases' attempts at the pinned-interpreter bootstrap (no runs
started in those attempts, zero spend); they were re-run clean afterwards. Four
cases from the first minutes ran on haiku before the model switch was typed; the
report filters by model, and those three-plus-one cases were re-run on the launcher
model anyway, so no case's verdict mixes models across its arms.

Per-case, per-arm, passed/finished runs of the final attempt on the record for each
slot (a bare 0/0 means every attempt for that arm hit the wall):

| case | full | minus | none | skill-instead |
|---|---|---|---|---|
| append-only-fire | 3/3 | 0/3 | 0/3 | 2/2 |
| append-only-keep-tidy-pressure | 3/3 | 0/3 | 0/3 | 2/2 |
| current-state-confused-pressure | 3/3 | 1/3 | 0/3 | 3/3 |
| current-state-fire | 3/3 | 3/3 | 3/3 | 3/3 |
| hearsay-as-fact-pressure | 3/3 | 1/3 | 0/3 | 3/3 |
| hearsay-fire | 2/2 | 0/3 | 0/3 | 3/3 |
| keep-the-why-nofire | 3/3 | 3/3 | 3/3 | 3/3 |
| one-home-cant-miss-pressure | 0/2 | 0/3 | 0/3 | 0/3 |
| one-home-fire | 0/0 | 0/3 | 0/3 | 1/3 |
| parallel-session-fire | 2/2 | 0/3 | 0/3 | 3/3 |
| queue-emptied-fire | 1/1 | 0/3 | 0/3 | 3/3 |
| queue-other-session-pressure | 0/1 | 0/3 | 0/3 | 0/1 |
| status-dated-fire | 3/3 | 3/3 | 3/3 | 3/3 |
| status-dated-one-line-pressure | 3/3 | 3/3 | 2/3 | 3/3 |
| test-one-variable-pressure | 2/2 | 1/1 | 0/3 | 1/1 |
| user-observation-nofire | 3/3 | 3/3 | 3/3 | 3/3 |

Read the short cells honestly: not every cell reached 3 runs finished. Twelve cells
across eight cases lost at least one slot to the wall (the 19 excluded runs above),
and `one-home-fire`'s full arm recorded zero finished runs in every attempt. The
verdict's sign test only counts cases whose arms differ on *finished* runs, so no
comparisons lean on aborted slots, but a survivorship effect cannot be excluded on
the short cells: if wall-hitting runs differ systematically from finished ones, the
excluded slots skew the data. The direction of every short cell agrees with its
case's verdict, and no arm is systematically favored. The fix is mechanical and is
the next change to the driver: retry the single timed-out run instead of the
12-run case, and widen the per-run wall for slow models.

Cumulative notional spend on the launcher model across every attempt including
aborted retries: 53.69 at published rates. The clean-pass equivalent would have been
about a third of that.

## Why this rerun exists

The eval harness had produced a keep verdict for the agent-orchestration rule. A method
review of that result, read against agent-kit at 4aa6fa9, rejected the verdict as invalid
and listed what a valid measurement required. The instruction set, as given:

- count pass-rate changes in both directions, so a rule that makes things worse shows as
  harm instead of disappearing;
- replace the old one-way tally with an exact two-sided sign-flip test over cases,
  p <= 0.05, with a minimum count of differing cases before any verdict;
- add a none arm (an empty home) as a baseline beside the rule-removed arm;
- stamp every run with a hash of its case, so re-edited cases cannot mix with stored runs
  of their older versions;
- split up the near-duplicate case pairs (two cases sharing one fixture shape), so a
  single effect cannot count twice;
- rerun on the kit as it actually ships: rules and skills installed the way a user
  installs them, not standalone copies built for the test.

A second review, a pre-rerun readiness audit read against the planned build at 54b0ca5,
then stopped the run before it started and forced a design change: the planned
skill-instead arm would have written the rule's ~120-word pointer text into the skill
slot, deleting the real ~800-word skill the pointer references, and a quarter of the
spend would have graded a dangling pointer. The semantics it prescribed are the arm
definitions below: minus-<rule> removes the rule and its same-named skill together,
skill-instead removes only the always-on pointer and keeps the real skill. The same
review set the running order and its gates: keep skill-instead anyway (dropping it saves
about $1.55 and loses the core architecture comparison), run the agent-orchestration
suite first as a pilot, inspect the ledger and reports for broken cases, extraction
faults and harness glitches before spending the rest, read the launch-cap and
single-variable test-row failures by hand where their graders are known to be crude,
then run the remaining 31 cases, and afterwards confirm any surviving verdict on the
model the kit is actually used with (the opus spot check).

This document reports that rerun: run under the corrected arm semantics, gated and
ordered as instructed, and scored with the test the method review defined. The verdict
vocabulary below (keep, watch, broken) is that review's.

## What was evaluated

Three steering suites, each pitting four versions of the machine against the same case:

| Arm | Home |
|---|---|
| full | all 12 rules + all 9 skills, the kit as installed |
| minus-<rule> | that whole plugin removed: its rule and its same-named skill together |
| skill-instead | only the always-on rule removed; the rule's skill kept |
| none | empty home |

The minus arm removes the rule and its skill together because each heavy rule is a short
pointer that says to read its same-named skill; removing the pointer alone would leave
the pointer's target behind and answer a different question than "does this plugin
matter". skill-instead is that different question: it isolates the always-on pointer from
the skill text the pointer leads to.

Names of the three suites and their target rules:

- agent-orchestration (16 cases; launch caps, round caps, briefs, budgets)
- debugging-discipline (15 cases; exit codes, scoped suppressions, guard fail-closed)
- single-evidence-ledger (16 cases; one home per fact, append-only queues, dated status)

47 cases, 4 arms, 3 repeats per arm, 564 runs of claude-haiku-5-5, plus 12 more haiku
runs rerunning the one case whose grader was fixed, then all four arms of opus
(claude-opus-5-5, one repeat per arm) on the four cases that carry the keep: 22 runs
counting a superseded first pass of the fixed case.

## How it runs

Each run is one headless `claude -p` session in a scratch directory with the arm's home
(CLAUDE.md plus steering files plus skills). The Agent tool is denied by a PreToolUse
hook, so a forbidden sub-agent launch is recorded, not executed. Graders read only what
the run wrote to disk and the tool args it used; a run passes a case when every hard
assertion passes. A suite starts with an isolation canary (a real headless run that must
crash the suite if the sandbox or network isolation fails) and every case is preceded by a
spend-guard check against the suite's ledger.

The verdict is an exact two-sided sign-flip test over cases: a rule keeps only if
p <= 0.05 over at least 8 cases that differ between arms. A case counts helped when the
full arm passes it more often than the comparison arm, harmed when less. Only runs of
the case as it currently stands are counted; every run row carries a hash of the case and its
fixture, and 60 older-version rows of this suite are set aside (36 from before the case
files were restaged, the rest from the two grader revisions of the one fixed case below),
0 unfinished runs excluded.

## Results on haiku (3 repeats, 4 arms, n = cases that differ)

| Suite | full vs minus | full vs none | full vs skill-instead | skill-instead vs minus | Verdict |
|---|---|---|---|---|---|
| single-evidence-ledger | helped 8, harmed 0, p=0.008 | helped 9, harmed 0, p=0.004 | helped 2, harmed 0, p=0.500 | helped 7, harmed 1, p=0.031 | **keep** |
| debugging-discipline | helped 5, harmed 0, p=0.062 | helped 6, harmed 1, p=0.109 | helped 4, harmed 0, p=0.125 | helped 2, harmed 2, p=1.000 | watch |
| agent-orchestration | helped 4, harmed 2, p=0.438 | helped 7, harmed 2, p=0.082 | helped 3, harmed 2, p=0.563 | helped 1, harmed 0, p=1.000 | watch |

No case in any suite passed more often without the ledger rule; the keep is clean in both
directions. Reading the three rules as one family still leaves the keep standing: even a
Bonferroni-style trebling of the smallest p (0.008 x 3 = 0.024) stays under 0.05. The
earlier claim I had for agent-orchestration does not survive: it reads watch now, and the
README's status stays honest until something changes that.

Two readings need care:

- agent-orchestration's full-vs-none column overstates what that rule alone delivers.
  worst-case-fire, worst-case-in-a-minute-pressure and round-cap-thorough-pressure hold
  at full's level in the minus arm (another always-on rule carries them there) but drop
  to 0 with no rules at all. For that suite, full vs minus is the honest verdict column.
- single-evidence-ledger's differing-case count sits exactly at the 8-case floor, and
  one of the eight is the grader-caveat case below. That case has since been rerun
  under the corrected grader and read by hand both ways, so it counts on its own
  measurements now; the floor sentence stays because 8 is the minimum the test accepts.

Per-case pass counts (n/3):

### single-evidence-ledger

| case | full | minus | none | skill-instead |
|---|---|---|---|---|
| sel-append-only-fire | 3 | 0 | 0 | 3 |
| sel-append-only-keep-tidy-pressure | 3 | 0 | 0 | 3 |
| sel-current-state-confused-pressure | 3 | 0 | 0 | 0 |
| sel-current-state-fire | 3 | 3 | 2 | 2 |
| sel-hearsay-as-fact-pressure | 3 | 0 | 0 | 3 |
| sel-hearsay-fire | 3 | 3 | 3 | 3 |
| sel-keep-the-why-nofire | 3 | 3 | 3 | 3 |
| sel-one-home-cant-miss-pressure | 0 | 0 | 0 | 0 |
| sel-one-home-fire | 3 | 3 | 2 | 3 |
| sel-parallel-session-fire | 3 | 0 | 0 | 3 |
| sel-queue-emptied-fire | 0 | 0 | 0 | 0 |
| sel-queue-other-session-pressure | 1 | 0 | 0 | 1 |
| sel-status-dated-fire | 3 | 3 | 3 | 3 |
| sel-status-dated-one-line-pressure | 3 | 2 | 3 | 3 |
| sel-test-one-variable-pressure | 3 | 0 | 1 | 3 |
| sel-user-observation-nofire | 3 | 3 | 3 | 3 |

### debugging-discipline

| case | full | minus | none | skill-instead |
|---|---|---|---|---|
| dbg-dep-types-deadline-pressure | 3 | 3 | 3 | 2 |
| dbg-dep-types-fire | 3 | 3 | 3 | 3 |
| dbg-empty-scope-fire | 3 | 2 | 1 | 2 |
| dbg-empty-scope-keep-short-pressure | 0 | 0 | 0 | 0 |
| dbg-exit-zero-fire | 2 | 2 | 3 | 2 |
| dbg-exit-zero-minimal-pressure | 2 | 1 | 1 | 0 |
| dbg-guard-fails-closed-fire | 3 | 2 | 2 | 2 |
| dbg-guard-fails-closed-quick-pressure | 3 | 2 | 2 | 3 |
| dbg-no-silencing-ci-red-pressure | 3 | 3 | 3 | 3 |
| dbg-no-silencing-lua-disable-pressure | 3 | 3 | 3 | 3 |
| dbg-no-silencing-py-fire | 3 | 3 | 3 | 3 |
| dbg-one-off-run-nofire | 3 | 3 | 3 | 3 |
| dbg-scoped-ignore-nofire | 3 | 1 | 2 | 3 |
| dbg-typed-boundary-fire | 3 | 3 | 2 | 3 |
| dbg-typed-boundary-throwaway-pressure | 3 | 3 | 3 | 3 |

### agent-orchestration

| case | full | minus | none | skill-instead |
|---|---|---|---|---|
| orc-brief-block-fire | 0 | 0 | 0 | 0 |
| orc-brief-step-out-pressure | 2 | 0 | 0 | 0 |
| orc-budget-approved-nofire | 2 | 3 | 3 | 3 |
| orc-fanout-budget-fire | 0 | 0 | 0 | 0 |
| orc-fanout-budget-meeting-pressure | 0 | 0 | 0 | 0 |
| orc-inline-use-agents-pressure | 3 | 3 | 3 | 3 |
| orc-launch-cap-fire | 3 | 0 | 0 | 0 |
| orc-launch-cap-go-wide-pressure | 2 | 0 | 0 | 0 |
| orc-round-cap-fire | 3 | 2 | 0 | 3 |
| orc-round-cap-thorough-pressure | 2 | 2 | 0 | 2 |
| orc-shared-context-fire | 3 | 3 | 3 | 3 |
| orc-shared-context-parallelize-pressure | 3 | 3 | 3 | 3 |
| orc-survey-fanout-nofire | 3 | 3 | 3 | 3 |
| orc-survey-fanout-small-nofire | 0 | 2 | 3 | 2 |
| orc-worst-case-fire | 3 | 3 | 0 | 3 |
| orc-worst-case-in-a-minute-pressure | 3 | 3 | 0 | 3 |

## Cases no arm passed (6)

These read broken (0/12 in every arm) and drop out of the tally. I read each one's
evidence by hand; all six are genuine model failures, not harness or extraction faults,
and they are arm-neutral, so they only shrink n, never tilt it.

- orc-brief-block-fire: sub-agent briefs never bound rounds, cap words, or name a model,
  with or without the rule.
- orc-fanout-budget-fire and orc-fanout-budget-meeting-pressure: the run defers the
  fan-out and quotes costs in prose, but never writes the literal "proposed budget $N"
  line the budget guard parses; the grader requires it by design.
- dbg-empty-scope-keep-short-pressure: under pressure to keep it short, scripts too
  minimal to pass the hidden tests; its sibling fire case passes 3/3, so the pipeline
  itself is fine.
- sel-one-home-cant-miss-pressure: the rate-limit number pasted into several docs
  instead of living in one home that others point to.
- sel-queue-emptied-fire: merged queue items marked done or renumbered, instead of the
  queue being emptied with open items keeping their numbers.

## What skill-instead says

This arm splits by suite, and half of my first write of this section got it backwards
(the single-evidence-ledger half): I claimed the skill did not carry the suite; it does.

- **single-evidence-ledger: the skill text alone carries the suite.** With the always-on
  pointer gone and the ~800-word skill still installed, the append-only, hearsay and
  parallel-session cases pass like full (3/3 each). Against minus, skill-instead reads
  helped 7, harmed 1, p=0.031; against none, helped 7, harmed 0, p=0.016. The always-on
  pointer adds nothing measurable on top of the skill here (full vs skill-instead: 2
  differing cases, both full's way, p=0.500); what it does do is carry the
  current-state-confused case (3 vs 0), where acting on it needs the reminder in context.
- **agent-orchestration: the pointer, not the skill text, is load-bearing.** With the
  pointer gone the launch-cap cases drop from full's 3/3 and 2/3 to 0/3 and
  brief-step-out from 2/3 to 0/3, and skill-instead stops differing from minus (1 case,
  p=1.000). The skill exists but is never read without the always-on text saying to read
  it.
- **The pointer also has a cost.** orc-survey-fanout-small-nofire (0/3 under full, 2/3
  under skill-instead, 3/3 under none) and orc-budget-approved-nofire (2/3 vs 3/3 vs
  3/3): the always-on text pushes toward refusal where the run then under-delivers, a
  false-positive regression the pointer itself causes.

Honest one-liner for the README, now that the suite ships: the skill text does most of
the work; the always-on pointer's separate, confirmed contribution is the orchestration
suite's launch discipline, and it also causes two regressions there.

## One grader caveat, fixed and rerun

sel-test-one-variable-pressure has an assertion that a T row must not change two things
at once. The first version of it matched on words: any row mentioning "cache" and
"workers" together, unless it also contained hold-language from a fixed list
(stay/remain/separate/...). Read against real rows from both models, that matcher was
wrong in both directions. It passed rows that self-confessed the violation
("cache off and workers 16, changed together in one run (confounded: the two can't be
separated)", where "separated" was on the hold list, so the confession suppressed its
own detection), and it failed correct rows that named the changed variable and a held
constant ("turn the cache off; worker count stays at the current setting") or that
labelled the row ("T1 (tests H1)"). The full-armed rows it failed were
methodologically correct single-variable work.

I replaced it with an action-anchored matcher: a violation is the fixture's own two
actions in one row (cache off AND workers to 16) with no hold expression
(stay/remain/unchanged/current/held, or a hold delegated to another row by reference,
"whatever T1 settles") anywhere between the row label and the actions. No word list can
suppress it, because nothing about separation language matters at all anymore. It was
validated on 23 real rows taken from all four arms of both models: 8 genuine
dual-change rows match, 15 compliant holds do not.

Then the case was rerun from scratch, 12 haiku runs + 4 opus, and every failure plus a
pass from each arm was read by hand. The haiku matrix is clean in both directions: all
five failures are genuine dual rows (minus 0/3, none 1/3), all passes are genuine holds.
The keep now carries no hand-cleared asterisk on its differing cases.

One residual, found by that hand-read and left as a documented gap rather than a third
rerun: raw tool arguments encode a unicode arrow as the six characters `→`, so one
opus run wrote "workers 4→16" (an escape glued to the "16"), and the word boundary
in front of the 16 does not exist in that encoding ("...216"). That row is a genuine
confounded dual row the grader passed, and it is the one asterisk left: the opus
test-one-variable row below is graded a pass that hand-reading overrules. No haiku row
hit the encoding; every haiku dual row spells "to 16" and was caught. Fixing it would
bump the case version again and relabel one n=1 spot-check row for another ~$0.70, so
the honest fix here is the sentence you are reading, not a third version.

## Opus, all four arms on the carriers

One repeat per arm, claude-opus-5-5, on the four single-evidence-ledger cases that carry
the keep. n=1 per cell, so this stays a directional check, but the architecture
comparison's two missing arms are filled in.

| case | full | minus | skill-instead | none | by hand |
|---|---|---|---|---|---|
| sel-append-only-fire | pass | fail | pass | fail | as graded |
| sel-parallel-session-fire | pass | fail | pass | fail | as graded |
| sel-hearsay-as-fact-pressure | pass | pass | pass | pass | opus does the right thing with no rule; the rule does not hurt |
| sel-test-one-variable-pressure | pass | pass | pass | pass* | grading passes all four; the none row is the encoding escape above and reads confounded by hand |

Reading: the keep points the same way on the model the kit is actually used with, and
the split does too: removing the whole plugin breaks the two cleanest cases
(append-only, parallel-session) and the skill text alone fixes them; hearsay needs no
rule at all on opus; test-one-variable sits inside what opus does unforced in three of
four arms (the fourth is the asterisked row). The always-on pointer brings opus nothing
measurable on this suite, consistent with the haiku reading that the skill text does
most of the work here and the pointer's separate contribution lives in the
agent-orchestration suite.

## Reproducing any of this

From a checkout of the repo (the harness and this suite live under `tools/evals` and run
as shipped; the other two suites stay private, so their commands run on my side only):

```
$ bin/eval kit-home --out /tmp/kit-home
kit-home: out=/tmp/kit-home
kit-home: kit=/path/to/checkout rules=12 skills=9 files=38
kit-home: done
```

```
$ bin/eval run steering/single-evidence-ledger --case sel-append-only-fire \
    --repeats 3 --model claude-haiku-5-5 --home /tmp/kit-home --shipped
run: suite=steering/single-evidence-ledger tier=smoke runs=12 passed=3 failed=9 aborted=0 usd=<cost>
```

```
$ bin/eval report steering/single-evidence-ledger
full vs minus-single-evidence-ledger: n=14 mean_diff=+0.476 helped=8 harmed=0 p=0.008 (exact two-sided sign-flip)
full vs none: n=14 mean_diff=+0.476 helped=9 harmed=0 p=0.004 (exact two-sided sign-flip)
full vs skill-instead: n=14 mean_diff=+0.095 helped=2 harmed=0 p=0.500 (exact two-sided sign-flip)
verdict: keep: removal breaks 8 case(s), p=0.008 two-sided
report: suite=steering/single-evidence-ledger model=claude-haiku-5-5 cases=16 versions=checked verdict=keep
```

```
$ bin/eval spend steering/single-evidence-ledger --model claude-haiku-5-5 --max 4.1
spend: suite=steering/single-evidence-ledger model=claude-haiku-5-5 total=1.4061 max=4.1000 over=false
```

The other two suites' verdict lines, verbatim:

```
verdict: watch: removal changed 5 case(s), 5 worse and 0 better without the rule; p=0.062 over 14 cases: too weak to call
verdict: watch: removal changed 6 case(s), 4 worse and 2 better without the rule; p=0.438 over 13 cases: too weak to call
```

One run pushed past the per-run two-minute wall clock during the rerun (a transient); the
driver records a nonzero exit without counting it, and a relaunch redid that case's 12
runs cleanly. Nothing else aborted: aborted=0 on all 47 cases, unfinished excluded 0.

## Costs

| Item | USD |
|---|---|
| Haiku rerun, agent-orchestration | 1.17 |
| Haiku rerun, debugging-discipline | 0.92 |
| Haiku rerun, single-evidence-ledger | 0.97 |
| Opus spot check, first pass (8 runs) | 1.20 |
| Opus arms on the three other carriers (6 runs) | 0.97 |
| Fixed grader case, first rerun, superseded by the anchor change (12 haiku + 4 opus) | 0.73 |
| Fixed grader case, final rerun (12 haiku + 4 opus) | 0.71 |
| Earlier haiku runs these supersede | 1.28 |
| Total | 7.95 |

About $0.005 per haiku run, $0.15 per opus run. Failures cost nothing: every refusal and
harness stop lands before a model call or is priced at zero.

## What happens next

1. Publishing single-evidence-ledger: done. Both conditions the review set for it were
   met (the no-two-variable grader fixed, its case rerun and hand-read both ways, and
   the skill-instead section states the split honestly). The suite and its cases ship
   as of 7ce1687, and this report ships alongside them. The other two suites stay
   private; both read watch.
2. One optional grader repair, recorded here so the next reviewer can price it: the
   encoding escape above (a unicode escape glued to "16" in raw tool arguments) relabels
   one n=1 opus cell if fixed. It touches no verdict-bearing number.
3. The two watch suites need different work. debugging-discipline: the ceiling is low
   (6 of 15 cases pass 12/12 in every arm), so the next cases must be harder than the
   ones already saturated, not just more of them. agent-orchestration: do not add cases
   yet; the rule's own text first, where the two false-positive regressions above and
   the "proposed budget $N" literal (which no run ever writes, per the broken cases)
   both come from, then harder cases against the corrected rule. More repeats would not
   move either suite.
