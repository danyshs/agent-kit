# git-guards

Hooks that watch `git push` and `gh pr` Bash calls. Both gates print one refusal line
that says the fix; the third consecutive refusal of one gate names the override token.

## The two gates

**fork-pr-check** — in a clone with two or more git remotes, a bare `gh pr view` /
`gh pr checks` resolves against whichever repo `gh` guesses, which is often not the
upstream you care about, and reports nothing — indistinguishable from "no PR exists"
until a PR you missed bites you. The gate refuses a bare `gh pr <verb>` in a
multi-remote repo until `gh repo set-default <upstream>/<repo>` has been run once, or
the command passes `--repo` itself. `GH_FORK_OK=1` overrides for a one-off.

**pre-push** — two sub-checks:

- `git push --no-verify` is refused unless the command carries `REVIEW_DONE=1`, so
  skipping review and hooks is always a named, deliberate act.
- The *first* push of a branch that has no upstream yet is refused unless a review
  stamp is on record: `<git-dir>/review-stamp` containing exactly the reviewed
  `git rev-parse HEAD`. Run your review pass, then:

  ```sh
  git rev-parse HEAD > "$(git rev-parse --git-dir)/review-stamp"
  ```

  (The repo's `lint.sh` gate or your own review flow writes this. A stamp voids itself
  the moment HEAD moves: push → commit → push needs a fresh review.)

Branch pushes to `main`/`master`, branches that already have an upstream, dry runs
(`-n`/`--dry-run`), and refspec deletes never trip the gate.

## Terminal pushes

`git-guards` only sees pushes Claude Code makes through Bash. For pushes you type
yourself, `git-hook/pre-push` in this plugin is the standalone version of the same
first-push check, to install as a repo-local git hook.

## State

Refusal counts live in the temp dir keyed by session id (`agent-kit-git-guard-*.json`);
any pass of a gate resets its counter. Nothing else is written.
