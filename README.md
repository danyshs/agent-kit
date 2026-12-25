<p align="center"><img src="assets/header.svg" width="900" alt="agent-kit: small plugins that make Claude Code plan first, work from evidence, and write safer code"></p>

<p align="center"><a href="https://github.com/danyshs/agent-kit/actions/workflows/check.yml"><img src="https://github.com/danyshs/agent-kit/actions/workflows/check.yml/badge.svg" alt="check status"></a></p>

<p align="center"><a href="#plugins">Plugins</a> · <a href="#install">Install</a> · <a href="#how-it-works">How it works</a> · <a href="#plugin-docs">Plugin docs</a></p>

*Updated December 2026 · tested on macOS · Apache-2.0*

Claude Code tends to write code before checking assumptions, treat an exit code of 0 as proof a check passed, or implement unchallenged plans. agent-kit splits my setup into small plugins that add explicit checks.

Three layers do the work. Hooks catch what a script can decide (budgets, unreviewed pushes). Thin rules (under 30 words each) name the one moment a skill should be opened. Skills hold the detail, loaded only when their condition applies. The always-on rules together cost 352 words of context (`lint.sh` fails past 400, and also caps shipped skill-catalog descriptions at 575 words across 16 skills), so installing everything is cheap.

## Status badges

| Badge | What it means |
|---|---|
| **Proven** | An A/B eval measured the plugin changing what Claude does, the honest-way p ≤ 0.05: [report.md](tools/evals/steering/single-evidence-ledger/report.md) |
| **Experimental** | Used and tested (the scripts are unit-tested, CI runs on every push), but its effect on Claude's behavior is not measured yet. Badges move only on eval results. |

## Examples

The `guards` plugin refusing a sub-agent launch. I had typed `budget $5`, sub-agents had already spent $4.98, and the hook exits 2 so Claude Code blocks the launch:

```
guard: refused: spend $4.98 + launch floor $0.15 is over the budget; spent $4.98 of $5.00; fix: user types a higher 'budget $N' line; model sonnet
```

A brief with no scope or output bound is refused the same way, as is a launch past the active-launch cap, a model priced above Opus, and a turn past its token cap:

```
guard: refused: sub-agent brief missing scope or output bound; fix: state the objective (>=40 chars) and an explicit output format, scope, or round/word limit; model sonnet
```

The `git-guards` plugin catching a push of an unreviewed branch before it leaves the machine:

```
git-guard: refused: first push of branch 'fix/crash-on-mac' has no review stamp for HEAD (9a1f33c2); fix: run tiger-style review mode, then write the stamp: git rev-parse HEAD > "$(git rev-parse --git-dir)/review-stamp"
```

`traj` turns session logs into counts and never copies message text. Part of its report on the two sample sessions in `tools/trajectory/tests/fixtures/`:

```
| tool         | steps | with result | errors |
| read_file    | 5     | 4           | 0      |
| execute_bash | 3     | 3           | 1      |
| grep_search  | 2     | 2           | 1      |
```

CI runs `lint.sh` (ruff, pyright strict, shellcheck, actionlint, the rule and skill-catalog word caps, the rule/skill sync), the guard, git-guards, and rhino-owl tests, and the eval and trajectory suites on every push. Everything runs offline, and a skipped test fails the run. Code worth reading first:

- [`guard.py`](plugins/guards/scripts/guard.py): reads the transcript backwards in 1 MB blocks, counts each message's usage once, and caches byte offsets so an unchanged log is never re-parsed. Standard library only.
- [`git_guard.py`](plugins/git-guards/scripts/git_guard.py): two gates over `git push` and `gh pr`, each refusal naming its fix.
- [`isolation.py`](tools/evals/lib/isolation.py): an eval won't start with a tool name nobody has classified, so a bare file tool can't slip into a headless run.

## Plugins

Two tiers. Core installs with nothing else and asks nothing of your machine; Power assumes you want the pushback and the cost checks. Specialized ones sit inside Power behind a collapse for workflows not everyone has.

### Core (Starter pack, one command)

★ = in the Starter pack. Install all three together:

```
claude plugin install starter@agent-kit
```

| Plugin | What it does | Pick it if | Status |
|---|---|---|---|
| ★ [`single-evidence-ledger`](plugins/single-evidence-ledger/README.md) | Keeps what Claude knows trustworthy across sessions: every fact has one home, notes say when they were last checked, and long research or debugging keeps a `FACTS.md` where a guess can't pass as a fact until a test settles it. | Your work spans many sessions, or Claude acts on stale notes. | Proven |
| ★ [`antagonist-protagonist`](plugins/antagonist-protagonist/README.md) | Before you approve a plan, one read-only agent argues against it and another checks the fixes didn't go too far. You get one table to decide from. | You approve plans and want the weak spots shown first. | Experimental |
| ★ [`tiger-style`](plugins/tiger-style/README.md) | TigerBeetle's TigerStyle: safety first, a limit on everything, lots of assertions. Rules for Python, TypeScript, Rust, Go, C, C++, Java, Lua and fish; Claude reads only the file for the language at hand. | You want stricter, safer code or a hard code review. | Proven (skill: 9/9 planted bugs) |

### Power

Install each separately with `claude plugin install <name>@agent-kit`.

<details open>
<summary><strong>Everyday</strong></summary>

| Plugin | What it does | Pick it if | Needs | Status |
|---|---|---|---|---|
| [`guards`](plugins/guards/README.md) | Hooks that refuse a sub-agent launch with no scope or output bound, over the budget you typed, past the active-launch cap, or above a model price ceiling; and stop a turn past its token cap. Includes the orchestration skill for the judgment calls the hooks can't make. | You pay per token, or Claude fans out agents too easily. | python3 | Experimental (hooks are deterministic and unit-tested) |
| [`when-to-ask`](plugins/when-to-ask/README.md) | Claude does safe, undoable work without asking, and runs every check once before saying "done". | Claude asks you too much, or says "done" too early. | | Experimental |
| [`egm-helper`](plugins/egm-helper/README.md) | Spots when a task needs a design doc before any code, then runs it through Google's EGM review: fresh reviewers who see only the doc. | Claude keeps building the wrong thing, or you want to sign off before it starts. | `egm` ([adding EGM](#adding-egm)) | Experimental |
| [`debugging-discipline`](plugins/debugging-discipline/README.md) | Twenty-one debugging rules, each from a real mistake. The everyday seven load first when the skill opens; deep-repro and ship-provenance files open when their condition applies. | You debug with Claude at all. | | Experimental |
| [`git-guards`](plugins/git-guards/README.md) | Hooks that catch git pushes you didn't review and bare `gh pr` lookups in fork clones that silently resolve against the wrong repo. | You push branches from Claude Code, or contribute through forks. | python3 | Experimental (hooks are deterministic and unit-tested) |
| [`diff-adversary`](plugins/diff-adversary/README.md) | Execution-proven diff checks: `blast-radius` proves the one safety fact beyond a diff by running real code; `interrogate` tests a committed diff and keeps only runnable repros. | You want runnable proof on a risky diff instead of speculative review prose. | | Experimental |
| [`verify-harness`](plugins/verify-harness/README.md) | Generates and maintains a project-local `.claude/skills/verify-<app>/` harness with a feature map, doctor check, visual stress matrix, and durable proof artifacts. | Your repo has no scripted way to drive and prove real UI/CLI/service behavior. | | Experimental |
| [`ux-loop`](plugins/ux-loop/README.md) | Closed-loop UI/UX engineering: `ux-audit-loop` alternates domain personas, platform standards, slop subtraction, and live visual stress-matrix passes with a deterministic contrast/lint/PNG gate; `ux-prototype-arena` compares throwaway variants before major redesigns. | You build or polish real UIs and want visual proof across breakpoints and 200% font scale. | python3 | Experimental |
| [`kit-router`](plugins/kit-router/README.md) | One entry point for the kit: `/kit-router` maps an unstructured task to at most two installed skills and runs them; `kit-help` recommends skills and one prompt without executing. | You don't want to remember which installed skills fit a messy task. | | Experimental |

</details>

<details>
<summary><strong>Specialized</strong></summary>

| Plugin | What it does | Pick it if | Needs | Status |
|---|---|---|---|---|
| [`rhino-owl`](plugins/rhino-owl/README.md) | Runs up to four throwaway prototypes, each with a dollar cap you approve, to answer a question reading can't. Keeps the findings, throws the code away. | You hit questions where the docs are thin or contradict each other. | `guards` | Experimental |
| [`meaning-before-mechanism`](plugins/meaning-before-mechanism/README.md) | Before Claude patches a project you don't own, it states what the code means, cold-reads the patch as the maintainer, and answers the one question that would kill it. | You send patches upstream and don't want them rejected on a point a minute of reading would have caught. | | Experimental |

</details>

## Install

You need [Claude Code](https://code.claude.com/docs/en/setup): `claude --version` should print a version number. Add the kit, then install what you picked.

```
claude plugin marketplace add danyshs/agent-kit
claude plugin install starter@agent-kit
```

Start a new Claude Code session afterwards, since rules load when a session starts.

**Check it worked:** inside a session, ask Claude *"Quote every line in your context that starts with rule:"*. You should get one line per installed rule, like `rule: single-evidence-ledger`.

For any other plugin: `claude plugin install <name>@agent-kit`. To remove one: `claude plugin uninstall <name>@agent-kit`. `guards` and `git-guards` need python3; `turn-sound`, which is not in the marketplace, would need jq or ffmpeg. To check what you have, run the doctor script from the copy of this repo that Claude Code keeps once the marketplace is added:

```
sh ~/.claude/plugins/marketplaces/agent-kit/bin/doctor
```

### Adding EGM

`egm-helper` builds on Google's EGM (Elephant-Goldfish Model) plugin, a separate install:

```
claude plugin marketplace add google/elephant-goldfish-model
claude plugin install egm@egm
claude plugin install egm-helper@agent-kit
```

## How it works

### Plans get argued over before code

`egm-helper` and `antagonist-protagonist` together. For any task where "how should this work?" has more than one honest answer, Claude writes a design doc first. Fresh reviewers who see only the doc look for holes. Then an antagonist argues against the plan and a protagonist checks the fixes didn't go too far. You get one table, approve it, and Claude builds what the doc says and nothing more. Small, clear fixes skip all of this. `antagonist-protagonist` on its own runs the last two reviewers on any plan you're about to approve.

<p align="center"><img src="assets/plan-flow.svg" width="900" alt="Design doc, fresh reviewers, antagonist, protagonist, you approve, Claude builds the doc"></p>

### Guesses become facts

For research, debugging or reverse-engineering that runs past one session, Claude keeps a `FACTS.md` with five kinds of rows: facts (with evidence), policies (external rules quoted in their own words), hypotheses, tests (written before the change, one variable each) and conclusions drawn from them. Rows are never deleted or reused, so notes can't quietly drift out of date.

### Prototypes answer what reading can't

When the docs are thin or the forums disagree, `rhino-owl` runs up to four throwaway prototypes, each with a dollar cap you approve. A fresh run then turns what they built and how they failed into rows for `FACTS.md`. The prototype code is thrown away, and anything learned from code that can't simply be copied crosses as recorded rows to a writer who never opened the source.

## Status

**A personal setup, shared as is.** I use it on macOS with the Claude Code version in [`SNAPSHOT`](SNAPSHOT), and CI runs the guard, git-guard, evals and trajectory tests on macOS and Ubuntu 24.04. Windows is untested. Questions and bugs go to [GitHub issues](https://github.com/danyshs/agent-kit/issues).

**Proven vs Experimental.** I test whether each rule changes what Claude does, with and without it, four ways: the full plugin, the plugin removed, an empty setup, and the skill alone without the always-loaded rule text. [`single-evidence-ledger`](tools/evals/steering/single-evidence-ledger/) is the only steering rule to pass so far: all 8 cases that differ between having it and not went its way (p=0.008), and its skill alone still beats having the plugin removed (p=0.031), which is what earned it a Proven badge. Its thin router goes through the same gates: fire when the session matches, no harm when it doesn't. One earlier signal stands: with the tiger-style skill, Claude found 9 of 9 planted bugs of the kind it targets in review, against 6 of 9 without it (a small model, one suite). Every other badge reads Experimental until an eval moves it. The eight always-on rules together cost 352 words of context (`lint.sh` fails past 400, past 30 per router rule, and past 520 across shipped skill descriptions). The suites and their cases run as shipped from `tools/evals/`, and the full writeup (per-case tables, the grader fix, costs) is its [`report.md`](tools/evals/steering/single-evidence-ledger/report.md). The test tools are in [`tools/`](tools/README.md) to fork.

**Next:** a paid rerun of the shipped suite against its thinner v3 router, 3-case router gates for the remaining rules, and turning corrections I keep making into test cases.

## Plugin docs

Each plugin has a README with its parts, when each one runs, its settings and the files it writes:
[starter](plugins/starter/README.md) ·
[tiger-style](plugins/tiger-style/README.md) ·
[antagonist-protagonist](plugins/antagonist-protagonist/README.md) ·
[single-evidence-ledger](plugins/single-evidence-ledger/README.md) ·
[guards](plugins/guards/README.md) ·
[when-to-ask](plugins/when-to-ask/README.md) ·
[egm-helper](plugins/egm-helper/README.md) ·
[debugging-discipline](plugins/debugging-discipline/README.md) ·
[git-guards](plugins/git-guards/README.md) ·
[diff-adversary](plugins/diff-adversary/README.md) ·
[verify-harness](plugins/verify-harness/README.md) ·
[ux-loop](plugins/ux-loop/README.md) ·
[kit-router](plugins/kit-router/README.md) ·
[rhino-owl](plugins/rhino-owl/README.md) ·
[meaning-before-mechanism](plugins/meaning-before-mechanism/README.md)

A plugin is made of one or more of these parts. They differ in who runs them and what they cost:

| Part | What it is | Who runs it, and when | Context it costs |
|---|---|---|---|
| **Rule** | A thin entry point, `rule: <name>` (in a plugin it is `rules/<name>.1.json`; the plain `.md` copy is in the top-level [`rules/`](rules/)). Routing rules say in under 30 words when to open a skill; compact rules (guards, when-to-ask) hold their whole content. | A SessionStart hook prints it into Claude's context when a session starts. | All of it, every session |
| **Skill** | A longer guide in a folder with a `SKILL.md` and optional reference files for the conditions that call for them. | Claude loads it when a rule says to, or when your request matches its description. | One line until loaded |
| **Agent** | A helper with its own instructions and, here, read-only file access. | Claude starts it when a rule or skill says so. | Its own window; only its report comes back |
| **Claude Code hook** | A script Claude Code runs on an event: a session starting, a message sent, a tool about to run. | Claude Code, automatically. | None, unless it adds a line to your message |
| **Helper script** | A program that ships with a plugin. | Claude, through its shell, when a rule or skill says to. | None |

## Learn more

- [SETUP.md](SETUP.md): manual steps, removing things, copying rules by hand, and the repo layout.
- [tools/README.md](tools/README.md): the evals and trajectory tools, how they work and what they've found.

## Acknowledgements

- TigerStyle is by TigerBeetle (Apache-2.0); the original guide is included unchanged in `tiger-style`.
- EGM (the Elephant-Goldfish Model) is by Google: https://github.com/google/elephant-goldfish-model
- Several workflow concepts in `diff-adversary`, `verify-harness`, `ux-loop`, `kit-router`, `guards:orchestration`, `debugging-discipline`, `meaning-before-mechanism`, and `rhino-owl` were adapted in our own words from Lauren Tan's `pstack` (MIT): https://github.com/cursor/plugins/tree/main/pstack
- Everything else is Apache-2.0, see [LICENSE](LICENSE).
